import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { ENGINES, engineFor } from "./engines";
import type { Ctx, LabSnip, Playback } from "./engines/types";
import { runSelfTest, type SelfTestArgs } from "./selftest";

// ── helpers ──────────────────────────────────────────────────────────────

const fmt = (s: number) => {
  if (!isFinite(s) || s < 0) s = 0;
  const m = Math.floor(s / 60);
  return `${m}:${(s - m * 60).toFixed(2).padStart(5, "0")}`;
};
const uid = () => Math.random().toString(36).slice(2, 9);
const snipsKey = (p: string) => `lab.snips.${p}`;

interface LogLine {
  t: string;
  level: "info" | "warn" | "error";
  msg: string;
}

const C = {
  bg: "#0f1115",
  panel: "#171a21",
  border: "#2a2e38",
  text: "#e6e8ee",
  muted: "#8a90a0",
  accent: "#4f8cff",
  warn: "#e5a03a",
  err: "#ef5b5b",
  ok: "#3fb97f",
};
const btn: React.CSSProperties = {
  background: C.panel,
  color: C.text,
  border: `1px solid ${C.border}`,
  borderRadius: 4,
  padding: "4px 10px",
  cursor: "pointer",
  fontSize: 12,
};
const input: React.CSSProperties = {
  background: C.bg,
  color: C.text,
  border: `1px solid ${C.border}`,
  borderRadius: 3,
  padding: "2px 4px",
  fontSize: 12,
  width: 70,
};

// ── app ──────────────────────────────────────────────────────────────────

export function App() {
  const pb = useRef({ pos: 0, at: performance.now(), dur: 0, paused: true, speed: 1, path: null as string | null });
  const userVolume = useRef(100);
  const [, force] = useState(0);
  const [snips, setSnips] = useState<LabSnip[]>([]);
  const [logs, setLogs] = useState<LogLine[]>([]);
  const [stats, setStats] = useState<Record<string, string>>({});
  const statsRef = useRef<Record<string, string>>({});
  const snipsRef = useRef<LabSnip[]>([]);
  snipsRef.current = snips;
  const audio = useMemo(() => new AudioContext(), []);
  // Master output for engine audio (the self-test mutes it).
  const master = useMemo(() => {
    const g = audio.createGain();
    g.connect(audio.destination);
    return g;
  }, [audio]);
  const logsRef = useRef<LogLine[]>([]);
  const selfTesting = useRef(false);
  const logBox = useRef<HTMLDivElement>(null);

  const log = useCallback((msg: string, level: LogLine["level"] = "info") => {
    const d = new Date();
    const t = `${d.toLocaleTimeString()}.${String(d.getMilliseconds()).padStart(3, "0")}`;
    const line = { t, level, msg };
    logsRef.current = [...logsRef.current.slice(-1999), line];
    setLogs((l) => [...l.slice(-499), line]);
  }, []);

  const getPb = useCallback((): Playback => {
    const p = pb.current;
    const pos = p.paused ? p.pos : p.pos + ((performance.now() - p.at) / 1000) * p.speed;
    return { posS: pos, durS: p.dur, paused: p.paused, speed: p.speed, userVolume: userVolume.current, path: p.path };
  }, []);

  const ctx: Ctx = useMemo(
    () => ({
      log,
      seek: (s) => invoke("lab_seek", { seconds: s }),
      setVolume: (v) => invoke("lab_set_volume", { volume: v }),
      extractAudio: (path, start, end) => invoke<ArrayBuffer>("lab_extract_audio", { path, start, end }),
      audio,
      out: master,
      stat: (k, v) => {
        statsRef.current[k] = v;
      },
    }),
    [log, audio, master],
  );

  // mpv → lab
  useEffect(() => {
    const un = listen<{ name: string; value: unknown }>("lab-prop", (e) => {
      const p = pb.current;
      const { name, value } = e.payload;
      if (name === "time-pos" && typeof value === "number") {
        p.pos = value;
        p.at = performance.now();
        for (const eng of ENGINES) eng.tick(snipsRef.current.filter((s) => s.type === eng.type), getPb(), ctx);
      } else if (name === "duration" && typeof value === "number") p.dur = value;
      else if (name === "pause" && typeof value === "boolean") {
        p.paused = value;
        p.at = performance.now();
      } else if (name === "speed" && typeof value === "number") p.speed = value;
      else if (name === "path") {
        const path = typeof value === "string" ? value : null;
        if (path !== p.path) {
          p.path = path;
          for (const eng of ENGINES) eng.reset(ctx);
          if (path) {
            log(`opened ${path}`);
            if (!selfTesting.current) rememberLabRecent(path);
            if (!selfTesting.current) try {
              setSnips(JSON.parse(localStorage.getItem(snipsKey(path)) || "[]"));
            } catch {
              setSnips([]);
            }
          }
        }
      }
    });
    void invoke("lab_set_volume", { volume: 100 });
    return () => void un.then((f) => f());
  }, [ctx, getPb, log]);

  // Re-sync with mpv's REAL state on start-up and every 2 s. Events only
  // fire on change, so a value emitted before we were listening (e.g. the
  // initial pause=false) would otherwise leave the lab out of step.
  useEffect(() => {
    const sync = async () => {
      try {
        const st = await invoke<{ pause: boolean | null; timePos: number | null; duration: number | null; speed: number | null }>("lab_get_state");
        const p = pb.current;
        if (st.pause != null && st.pause !== p.paused) {
          p.paused = st.pause;
          if (st.timePos != null) p.pos = st.timePos;
          p.at = performance.now();
        }
        if (st.duration != null && st.duration > 0) p.dur = st.duration;
        if (st.speed != null) p.speed = st.speed;
      } catch {}
    };
    void sync();
    const t = window.setInterval(() => void sync(), 2000);
    (window as unknown as { __labSync?: () => Promise<void> }).__labSync = sync;
    return () => window.clearInterval(t);
  }, []);

  // Tick loop + UI refresh (~12 fps for the readouts).
  useEffect(() => {
    let raf = 0;
    let lastUi = 0;
    const loop = (t: number) => {
      const p = getPb();
      for (const eng of ENGINES) eng.tick(snipsRef.current.filter((s) => s.type === eng.type), p, ctx);
      if (t - lastUi > 80) {
        lastUi = t;
        setStats({ ...statsRef.current });
        force((n) => n + 1);
      }
      raf = requestAnimationFrame(loop);
    };
    raf = requestAnimationFrame(loop);
    return () => cancelAnimationFrame(raf);
  }, [ctx, getPb]);

  // Persist snips per file + let engines prepare (debounced).
  useEffect(() => {
    const path = pb.current.path;
    // Self-test snips are throwaway — never overwrite the user's saved ones.
    if (path && !selfTesting.current) localStorage.setItem(snipsKey(path), JSON.stringify(snips));
    const t = window.setTimeout(() => {
      for (const eng of ENGINES) {
        if (eng.prepare) void eng.prepare(snips.filter((s) => s.type === eng.type), getPb(), ctx);
      }
    }, 300);
    return () => window.clearTimeout(t);
  }, [snips, ctx, getPb, pb.current.dur]);

  // Unattended self-test when launched with --selftest.
  useEffect(() => {
    void invoke<SelfTestArgs | null>("lab_selftest_args").then((args) => {
      if (!args) return;
      selfTesting.current = true;
      log(`SELF-TEST: ${args.file} snip @${args.at}s len ${args.len}s → ${args.out}${args.audible ? "" : " (muted)"}`);
      void runSelfTest({
        args,
        ctx,
        getPb,
        setSnips,
        master,
        getLogs: () => logsRef.current.map((l) => `${l.t} ${l.level} ${l.msg}`),
      });
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    logBox.current?.scrollTo({ top: logBox.current.scrollHeight });
  }, [logs]);

  // WebAudio needs a user gesture before it will play.
  useEffect(() => {
    const resume = () => void audio.resume();
    window.addEventListener("pointerdown", resume);
    window.addEventListener("keydown", resume);
    return () => {
      window.removeEventListener("pointerdown", resume);
      window.removeEventListener("keydown", resume);
    };
  }, [audio]);

  const p = getPb();

  const openFile = async () => {
    const f = await openDialog({ multiple: false, directory: false });
    if (typeof f === "string") await invoke("lab_open", { path: f }).catch((e) => log(String(e), "error"));
  };
  const addSnip = () => {
    const start = Math.max(0, +p.posS.toFixed(2));
    const eng = ENGINES[0]!;
    const params: LabSnip["params"] = {};
    for (const f of eng.fields) params[f.key] = f.default;
    setSnips((s) => [...s, { id: uid(), type: eng.type, startS: start, endS: +(start + 2).toFixed(2), params }]);
  };
  const update = (id: string, patch: Partial<LabSnip>) =>
    setSnips((s) => s.map((x) => (x.id === id ? { ...x, ...patch } : x)));

  return (
    <div style={{ background: C.bg, color: C.text, minHeight: "100vh", font: "13px system-ui, sans-serif", padding: 12 }}>
      {/* Transport */}
      <div style={{ display: "flex", gap: 8, alignItems: "center", flexWrap: "wrap" }}>
        <b style={{ marginRight: 8 }}>FVP Snip Lab</b>
        <button style={btn} onClick={() => void openFile()}>Open video…</button>
        <RecentsMenu onPick={(path) => void invoke("lab_open", { path }).catch((e) => log(String(e), "error"))} />
        <span style={{ color: C.muted, maxWidth: 420, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }} title={p.path ?? ""}>
          {p.path ? p.path.split(/[\\/]/).pop() : "no file"}
        </span>
        <span style={{ flex: 1 }} />
        <button style={btn} onClick={async () => { await invoke("lab_set_pause", { paused: !p.paused }); await syncNow(); }}>
          {p.paused ? "▶ Play" : "❚❚ Pause"}
        </button>
        <span style={{ fontFamily: "monospace" }}>{fmt(p.posS)} / {fmt(p.durS)}</span>
        <label style={{ color: C.muted }}>
          speed{" "}
          <select style={input} value={p.speed} onChange={(e) => void invoke("lab_set_speed", { speed: +e.target.value })}>
            {[0.5, 0.75, 1, 1.25, 1.5, 2].map((s) => <option key={s} value={s}>{s}×</option>)}
          </select>
        </label>
        <label style={{ color: C.muted }}>
          volume{" "}
          <input type="range" min={0} max={130} value={userVolume.current}
            onChange={(e) => { userVolume.current = +e.target.value; void invoke("lab_set_volume", { volume: userVolume.current }); }} />
        </label>
      </div>

      {/* Timeline */}
      <Timeline p={p} snips={snips} onSeek={(s) => void invoke("lab_seek", { seconds: s })} />

      <div style={{ display: "flex", gap: 12, marginTop: 10 }}>
        {/* Snips */}
        <div style={{ flex: 1, background: C.panel, border: `1px solid ${C.border}`, borderRadius: 6, padding: 10 }}>
          <div style={{ display: "flex", alignItems: "center", marginBottom: 8, gap: 8 }}>
            <b>Test snips</b>
            <span style={{ color: C.muted, fontSize: 11 }}>saved per video in the lab only — nothing touches FVP</span>
            <span style={{ flex: 1 }} />
            <button style={btn} disabled={!p.path} onClick={addSnip}>+ Snip at playhead</button>
          </div>
          {snips.length === 0 && <div style={{ color: C.muted }}>Open a video, move to a spot, then “+ Snip at playhead”.</div>}
          {snips.map((s) => {
            const eng = engineFor(s.type);
            return (
              <div key={s.id} style={{ display: "flex", gap: 6, alignItems: "center", flexWrap: "wrap", padding: "6px 0", borderTop: `1px solid ${C.border}` }}>
                <select style={{ ...input, width: 190 }} value={s.type}
                  onChange={(e) => {
                    const ne = engineFor(e.target.value)!;
                    const params: LabSnip["params"] = {};
                    for (const f of ne.fields) params[f.key] = s.params[f.key] ?? f.default;
                    update(s.id, { type: ne.type, params });
                  }}>
                  {ENGINES.map((e) => <option key={e.type} value={e.type}>{e.label}</option>)}
                </select>
                <label>start <input style={input} type="number" step={0.1} value={s.startS} onChange={(e) => update(s.id, { startS: +e.target.value })} /></label>
                <label>end <input style={input} type="number" step={0.1} value={s.endS} onChange={(e) => update(s.id, { endS: +e.target.value })} /></label>
                {eng?.fields.map((f) => (
                  <label key={f.key} title={f.help}>
                    {f.label}{" "}
                    {f.kind === "select" ? (
                      <select style={input} value={String(s.params[f.key] ?? f.default)}
                        onChange={(e) => update(s.id, { params: { ...s.params, [f.key]: e.target.value } })}>
                        {f.options!.map((o) => <option key={o}>{o}</option>)}
                      </select>
                    ) : (
                      <input style={input} type="number" min={f.min} max={f.max} step={f.step}
                        value={Number(s.params[f.key] ?? f.default)}
                        onChange={(e) => update(s.id, { params: { ...s.params, [f.key]: +e.target.value } })} />
                    )}
                  </label>
                ))}
                <span style={{ flex: 1 }} />
                <button style={btn} title="Jump to 7 s before the snip and play"
                  onClick={async () => {
                    void audio.resume();
                    await invoke("lab_seek", { seconds: Math.max(0, s.startS - 7) }).catch((e) => log(String(e), "error"));
                    await invoke("lab_set_pause", { paused: false }).catch((e) => log(String(e), "error"));
                    await syncNow();
                    log(`▶ test: playing from ${fmt(Math.max(0, s.startS - 7))} (7 s before the snip)`);
                  }}>
                  ▶ test
                </button>
                <button style={{ ...btn, color: C.err }} onClick={() => setSnips((x) => x.filter((y) => y.id !== s.id))}>✕</button>
              </div>
            );
          })}
        </div>

        {/* Stats */}
        <div style={{ width: 300, background: C.panel, border: `1px solid ${C.border}`, borderRadius: 6, padding: 10 }}>
          <b>Engine stats</b>
          {Object.keys(stats).length === 0 && <div style={{ color: C.muted, marginTop: 6 }}>Play through a snip to see numbers.</div>}
          {Object.entries(stats).map(([k, v]) => (
            <div key={k} style={{ display: "flex", justifyContent: "space-between", marginTop: 4 }}>
              <span style={{ color: C.muted }}>{k}</span>
              <span style={{ fontFamily: "monospace" }}>{v}</span>
            </div>
          ))}
          <div style={{ marginTop: 12, color: C.muted, fontSize: 11 }}>
            {ENGINES.map((e) => (
              <p key={e.type} style={{ margin: "6px 0" }}><b style={{ color: C.text }}>{e.label}:</b> {e.description}</p>
            ))}
          </div>
        </div>
      </div>

      {/* Log */}
      <div style={{ marginTop: 10, background: C.panel, border: `1px solid ${C.border}`, borderRadius: 6 }}>
        <div style={{ display: "flex", padding: "6px 10px", gap: 8 }}>
          <b>Log</b>
          <span style={{ flex: 1 }} />
          <button style={btn} onClick={() => void navigator.clipboard.writeText(logs.map((l) => `${l.t} ${l.level} ${l.msg}`).join("\n"))}>Copy</button>
          <button style={btn} onClick={() => setLogs([])}>Clear</button>
        </div>
        <div ref={logBox} style={{ height: 220, overflow: "auto", padding: "0 10px 8px", fontFamily: "monospace", fontSize: 11 }}>
          {logs.map((l, i) => (
            <div key={i} style={{ color: l.level === "error" ? C.err : l.level === "warn" ? C.warn : C.text }}>
              <span style={{ color: C.muted }}>{l.t}</span> {l.msg}
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}

function Timeline({ p, snips, onSeek }: { p: Playback; snips: LabSnip[]; onSeek: (s: number) => void }) {
  const dur = p.durS || 1;
  const pct = (s: number) => `${Math.max(0, Math.min(100, (s / dur) * 100))}%`;
  return (
    <div
      onClick={(e) => {
        const r = e.currentTarget.getBoundingClientRect();
        onSeek(((e.clientX - r.left) / r.width) * dur);
      }}
      style={{ position: "relative", height: 34, marginTop: 10, background: C.panel, border: `1px solid ${C.border}`, borderRadius: 4, cursor: "pointer" }}
      title="Click to seek"
    >
      {snips.map((s) => {
        const X = Number(s.params.crossfade_ms ?? 0) / 1000;
        const off = Number(s.params.offset_s ?? 0);
        const L = s.endS - s.startS + 2 * X;
        const src =
          s.type === "audio_replace"
            ? s.params.direction === "after"
              ? [s.endS + Math.max(0, off), s.endS + Math.max(0, off) + L]
              : [s.startS + Math.min(0, off) - L, s.startS + Math.min(0, off)]
            : null;
        return (
          <div key={s.id}>
            {src && (
              <div title="replacement source" style={{ position: "absolute", top: 20, height: 10, left: pct(src[0]!), width: `calc(${pct(src[1]!)} - ${pct(src[0]!)})`, background: "rgba(79,140,255,0.45)", borderRadius: 2 }} />
            )}
            <div title={`${s.type} ${s.startS}–${s.endS}`} style={{ position: "absolute", top: 4, height: 14, left: pct(s.startS), width: `calc(${pct(s.endS)} - ${pct(s.startS)})`, minWidth: 2, background: "rgba(239,91,91,0.75)", borderRadius: 2 }} />
          </div>
        );
      })}
      <div style={{ position: "absolute", top: 0, bottom: 0, width: 2, left: pct(p.posS), background: C.accent }} />
    </div>
  );
}

const syncNow = async () => {
  await (window as unknown as { __labSync?: () => Promise<void> }).__labSync?.();
};

// ── Recents: FVP's watch history (read-only) + files opened in the lab ──

interface Recent {
  path: string;
  ts: number; // epoch seconds
  title?: string | null;
  from: "FVP" | "lab";
}
const LAB_RECENTS = "lab.recents";

function rememberLabRecent(path: string) {
  try {
    const list: Recent[] = JSON.parse(localStorage.getItem(LAB_RECENTS) || "[]");
    const next = [{ path, ts: Math.floor(Date.now() / 1000), from: "lab" as const }, ...list.filter((r) => r.path !== path)];
    localStorage.setItem(LAB_RECENTS, JSON.stringify(next.slice(0, 20)));
  } catch {}
}

const ago = (ts: number) => {
  const m = Math.round((Date.now() / 1000 - ts) / 60);
  if (m < 60) return `${Math.max(1, m)} min ago`;
  const h = Math.round(m / 60);
  if (h < 24) return `${h} hr ago`;
  const d = Math.round(h / 24);
  return d === 1 ? "yesterday" : `${d} days ago`;
};

function RecentsMenu({ onPick }: { onPick: (path: string) => void }) {
  const [open, setOpen] = useState(false);
  const [items, setItems] = useState<Recent[]>([]);
  const [err, setErr] = useState<string | null>(null);
  const root = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;
    const close = (e: MouseEvent) => !root.current?.contains(e.target as Node) && setOpen(false);
    window.addEventListener("mousedown", close);
    return () => window.removeEventListener("mousedown", close);
  }, [open]);

  const load = async () => {
    let lab: Recent[] = [];
    try {
      lab = JSON.parse(localStorage.getItem(LAB_RECENTS) || "[]");
    } catch {}
    let fvp: Recent[] = [];
    try {
      const rows = await invoke<{ path: string; ts: number; title: string | null }[]>("lab_fvp_recents", { limit: 15 });
      fvp = rows.map((r) => ({ ...r, from: "FVP" as const }));
      setErr(null);
    } catch (e) {
      setErr(String(e));
    }
    const byPath = new Map<string, Recent>();
    for (const r of [...lab, ...fvp]) {
      const prev = byPath.get(r.path);
      if (!prev || r.ts > prev.ts) byPath.set(r.path, { ...r, title: r.title ?? prev?.title });
    }
    setItems([...byPath.values()].sort((a, b) => b.ts - a.ts).slice(0, 20));
  };

  return (
    <div ref={root} style={{ position: "relative" }}>
      <button style={btn} onClick={() => { if (!open) void load(); setOpen(!open); }}>
        Recents {open ? "▴" : "▾"}
      </button>
      {open && (
        <div style={{ position: "absolute", top: "100%", left: 0, marginTop: 4, width: 460, maxHeight: 420, overflow: "auto", background: C.panel, border: `1px solid ${C.border}`, borderRadius: 6, zIndex: 10, boxShadow: "0 6px 20px rgba(0,0,0,0.5)" }}>
          {err && <div style={{ padding: 8, color: C.warn, fontSize: 11 }}>Couldn't read FVP's history: {err}</div>}
          {items.length === 0 && !err && <div style={{ padding: 8, color: C.muted }}>No recent movies yet.</div>}
          {items.map((r) => (
            <div key={r.path} title={r.path}
              onClick={() => { setOpen(false); onPick(r.path); }}
              style={{ padding: "6px 10px", cursor: "pointer", display: "flex", gap: 8, alignItems: "baseline", borderBottom: `1px solid ${C.border}` }}
              onMouseEnter={(e) => (e.currentTarget.style.background = "#232733")}
              onMouseLeave={(e) => (e.currentTarget.style.background = "transparent")}>
              <span style={{ flex: 1, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                {r.title || r.path.split(/[\/]/).pop()}
              </span>
              <span style={{ fontSize: 10, color: r.from === "FVP" ? C.accent : C.ok, border: `1px solid ${C.border}`, borderRadius: 3, padding: "0 4px" }}>{r.from}</span>
              <span style={{ fontSize: 11, color: C.muted, whiteSpace: "nowrap" }}>{ago(r.ts)}</span>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
