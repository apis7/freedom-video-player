import { useEffect, useMemo, useRef, useState } from "react";
import { useAppStore } from "../state/appStore";
import { playerController } from "../controller/playerController";
import { askConfirm } from "../utils/confirmDialog";
import {
  editableSourceFile,
  formatSubTime,
  fvpSubtitlePath,
  parseSubTime,
  saveEditedSubtitles,
} from "../utils/subtitleEdit";

interface Props {
  /** Entry to open on (segment view); null opens the whole-file list. */
  startIndex: number | null;
  onClose: () => void;
}

interface Row {
  key: number;
  start: string;
  end: string;
  text: string;
}

const fileName = (p: string) => p.split(/[\\/]/).pop() ?? p;

/**
 * Subtitle editor (Creator → Subs row: double-click a line, or right-click →
 * Edit). Two views over one draft: a single line, or the whole timestamped
 * file. Saves to "<name>-fvp.srt" — the original is left alone unless the
 * user ticks "Move the original to the Recycle Bin".
 */
export function SubtitleEditModal({ startIndex, onClose }: Props) {
  const inc = useAppStore((s) => s.incrementOpenModalCount);
  const dec = useAppStore((s) => s.decrementOpenModalCount);
  const entries = useAppStore((s) => s.subtitleEntries);
  const subDelayMs = useAppStore((s) => s.subDelayMs);
  const currentFile = useAppStore((s) => s.currentFile);
  const showToast = useAppStore((s) => s.showToast);

  const initial = useMemo<Row[]>(
    () =>
      entries.map((e, i) => ({
        key: i,
        start: formatSubTime(e.start_ms),
        end: formatSubTime(e.end_ms),
        text: e.text,
      })),
    // Draft is a snapshot taken when the editor opens.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [],
  );
  const [rows, setRows] = useState<Row[]>(initial);
  const [view, setView] = useState<"segment" | "all">(startIndex == null ? "all" : "segment");
  const [cur, setCur] = useState(Math.max(0, Math.min(startIndex ?? 0, initial.length - 1)));
  const [bakeDelay, setBakeDelay] = useState(false);
  const [trashOriginal, setTrashOriginal] = useState(false);
  const [saving, setSaving] = useState(false);
  const listRef = useRef<HTMLDivElement>(null);

  const source = editableSourceFile();
  const target = currentFile ? fvpSubtitlePath(currentFile) : "";
  const canTrash = !!source && source !== target;
  const dirty = JSON.stringify(rows) !== JSON.stringify(initial);

  const invalid = useMemo(() => {
    const bad = new Set<number>();
    rows.forEach((r, i) => {
      const s = parseSubTime(r.start);
      const e = parseSubTime(r.end);
      if (s == null || e == null || e < s) bad.add(i);
    });
    return bad;
  }, [rows]);

  useEffect(() => {
    inc();
    return () => dec();
  }, [inc, dec]);

  const close = async () => {
    if (dirty && !(await askConfirm("Discard your subtitle edits?", { title: "Unsaved edits", okLabel: "Discard", destructive: true }))) return;
    onClose();
  };

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        void close();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  // Whole-file view opens scrolled to the current line.
  useEffect(() => {
    if (view !== "all") return;
    listRef.current?.querySelector(`[data-row="${cur}"]`)?.scrollIntoView({ block: "center" });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [view]);

  const update = (i: number, patch: Partial<Row>) =>
    setRows((rs) => rs.map((r, j) => (j === i ? { ...r, ...patch } : r)));
  const remove = (i: number) => {
    setRows((rs) => rs.filter((_, j) => j !== i));
    setCur((c) => Math.max(0, Math.min(c, rows.length - 2)));
  };
  /** Playhead → file time: the screen shows a line at file time + delay. */
  const playheadAsFileMs = () => Math.round(useAppStore.getState().position * 1000) - subDelayMs;
  const jumpTo = (i: number) => {
    const ms = parseSubTime(rows[i]?.start ?? "");
    if (ms != null) void playerController.seekTo((ms + subDelayMs) / 1000);
  };

  const save = async () => {
    if (invalid.size > 0) {
      const first = [...invalid][0]!;
      setCur(first);
      showToast(`Line ${first + 1} has a bad time (format h:mm:ss.mmm, end after start).`, "error", 6000);
      return;
    }
    setSaving(true);
    try {
      const out = rows.map((r) => ({
        start_ms: parseSubTime(r.start)!,
        end_ms: parseSubTime(r.end)!,
        text: r.text,
      }));
      const path = await saveEditedSubtitles(out, { bakeDelay, trashOriginal: canTrash && trashOriginal });
      showToast(`Subtitles saved: ${fileName(path)}`, "info", 4000);
      onClose();
    } catch (err) {
      showToast(`Couldn't save the subtitles:\n${err}`, "error", 9000);
    } finally {
      setSaving(false);
    }
  };

  const row = rows[cur];
  const inputCls =
    "bg-fvp-bg border rounded px-2 py-1 text-xs font-mono tabular-nums text-fvp-text outline-none focus:border-fvp-accent";
  const btn = "px-2 py-1 rounded text-[11px] text-fvp-text hover:bg-fvp-surface2 disabled:opacity-40";

  return (
    <div className="fixed inset-0 bg-black/60 z-[55] flex items-center justify-center p-6" onClick={() => void close()}>
      <div
        className="bg-fvp-surface border border-fvp-border rounded-lg shadow-2xl p-5 w-full max-w-3xl max-h-[85vh] flex flex-col"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-start justify-between mb-3 gap-3">
          <div className="min-w-0">
            <h3 className="text-sm font-semibold text-fvp-text">Edit subtitles</h3>
            <p className="text-[11px] text-fvp-muted mt-0.5 truncate" title={target}>
              Saves to <span className="text-fvp-text">{fileName(target)}</span>
              {source && source !== target ? <> — {fileName(source)} is left as it is.</> : null}
            </p>
          </div>
          <div className="flex items-center gap-1 shrink-0">
            <div className="flex rounded border border-fvp-border overflow-hidden text-[11px]">
              {(["segment", "all"] as const).map((v) => (
                <button
                  key={v}
                  onClick={() => setView(v)}
                  className={view === v ? "px-2 py-1 bg-fvp-accent text-white" : "px-2 py-1 text-fvp-muted hover:bg-fvp-surface2"}
                >
                  {v === "segment" ? "This line" : "Whole file"}
                </button>
              ))}
            </div>
            <button onClick={() => void close()} className="text-fvp-muted hover:text-fvp-text text-sm ml-2" title="Close (Esc)">
              ✕
            </button>
          </div>
        </div>

        {rows.length === 0 ? (
          <div className="text-xs text-fvp-muted italic p-3">No subtitle lines left.</div>
        ) : view === "segment" && row ? (
          <div className="space-y-3">
            <div className="flex items-center gap-2 text-[11px] text-fvp-muted">
              <button className={btn} disabled={cur === 0} onClick={() => setCur(cur - 1)}>◀ Previous</button>
              <span className="tabular-nums">Line {cur + 1} of {rows.length}</span>
              <button className={btn} disabled={cur >= rows.length - 1} onClick={() => setCur(cur + 1)}>Next ▶</button>
              <div className="flex-1" />
              <button className={btn} onClick={() => jumpTo(cur)} title="Seek the video to this line">Jump video here</button>
              <button className={`${btn} text-fvp-err`} onClick={() => remove(cur)} title="Delete this subtitle line">Delete line</button>
            </div>
            <div className="flex items-end gap-4">
              {(["start", "end"] as const).map((k) => (
                <label key={k} className="text-[11px] text-fvp-muted space-y-1">
                  <div>{k === "start" ? "Start" : "End"}</div>
                  <div className="flex gap-1">
                    <input
                      value={row[k]}
                      onChange={(e) => update(cur, { [k]: e.target.value })}
                      className={`${inputCls} w-32 ${invalid.has(cur) ? "border-fvp-err" : "border-fvp-border"}`}
                    />
                    <button
                      className={btn}
                      onClick={() => update(cur, { [k]: formatSubTime(playheadAsFileMs()) })}
                      title={`Set the ${k} to the playhead`}
                    >
                      ⇤ playhead
                    </button>
                  </div>
                </label>
              ))}
            </div>
            <textarea
              value={row.text}
              onChange={(e) => update(cur, { text: e.target.value })}
              rows={3}
              autoFocus
              className="w-full bg-fvp-bg border border-fvp-border focus:border-fvp-accent rounded px-3 py-2 text-sm text-fvp-text outline-none"
            />
          </div>
        ) : (
          <div ref={listRef} className="flex-1 min-h-0 overflow-y-auto bg-fvp-bg border border-fvp-border rounded">
            {rows.map((r, i) => (
              <div
                key={r.key}
                data-row={i}
                onFocus={() => setCur(i)}
                className={`flex items-start gap-2 px-2 py-1 border-b border-fvp-border/30 ${i === cur ? "bg-fvp-accent/10" : ""}`}
              >
                <button className="text-[10px] text-fvp-muted w-8 pt-1 text-right tabular-nums hover:text-fvp-accent" onClick={() => jumpTo(i)} title="Jump video here">
                  {i + 1}
                </button>
                <input value={r.start} onChange={(e) => update(i, { start: e.target.value })} className={`${inputCls} w-28 ${invalid.has(i) ? "border-fvp-err" : "border-fvp-border"}`} />
                <input value={r.end} onChange={(e) => update(i, { end: e.target.value })} className={`${inputCls} w-28 ${invalid.has(i) ? "border-fvp-err" : "border-fvp-border"}`} />
                <textarea
                  value={r.text}
                  onChange={(e) => update(i, { text: e.target.value })}
                  rows={Math.min(3, r.text.split("\n").length)}
                  className="flex-1 bg-fvp-bg border border-fvp-border focus:border-fvp-accent rounded px-2 py-1 text-xs text-fvp-text outline-none resize-none"
                />
                <button className="text-fvp-muted hover:text-fvp-err text-xs pt-1" onClick={() => remove(i)} title="Delete this line">✕</button>
              </div>
            ))}
          </div>
        )}

        <div className="mt-4 space-y-1.5 text-[11px] text-fvp-muted">
          {subDelayMs !== 0 && (
            <label className="flex items-center gap-2">
              <input type="checkbox" checked={bakeDelay} onChange={(e) => setBakeDelay(e.target.checked)} />
              Bake the current sync shift ({subDelayMs > 0 ? "+" : ""}{subDelayMs} ms) into the file, and reset the shift to 0
            </label>
          )}
          {canTrash && (
            <label className="flex items-center gap-2">
              <input type="checkbox" checked={trashOriginal} onChange={(e) => setTrashOriginal(e.target.checked)} />
              Move the original ({fileName(source!)}) to the Recycle Bin
            </label>
          )}
          <div>Times are the file's own. Line breaks you type are kept; italics/formatting tags in the original are not.</div>
        </div>

        <div className="flex justify-end gap-2 text-xs mt-3">
          <button onClick={() => void close()} className="px-3 py-1.5 text-fvp-text hover:bg-fvp-surface2 rounded">
            Cancel
          </button>
          <button
            onClick={() => void save()}
            disabled={saving || (!dirty && !bakeDelay)}
            className="px-3 py-1.5 bg-fvp-accent text-white rounded hover:opacity-90 disabled:opacity-50"
          >
            {saving ? "Saving…" : `Save to ${fileName(target)}`}
          </button>
        </div>
      </div>
    </div>
  );
}
