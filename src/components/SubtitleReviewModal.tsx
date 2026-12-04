import { useEffect, useMemo, useState } from "react";
import clsx from "clsx";
import { useAppStore } from "../state/appStore";
import { playback } from "../ipc";
import { formatTime } from "../utils/format";
import { toggleAllow, type SubtitleFlag } from "../utils/cleanSubtitles";

/**
 * Review list for Clean subtitles: every word that was masked (or allowed)
 * in the subtitles shown, with the line around it. Mask / Allow per word;
 * Allow decisions are saved in the profile (`subtitle_allows`).
 * Opens on the `fvp:open-subtitle-review` window event.
 */
export function SubtitleReviewModal() {
  const [open, setOpen] = useState(false);
  const [filter, setFilter] = useState<"all" | "masked" | "allowed">("all");
  const flags = useAppStore((s) => s.cleanSubsFlags);
  const entries = useAppStore((s) => s.subtitleEntries);
  const inc = useAppStore((s) => s.incrementOpenModalCount);
  const dec = useAppStore((s) => s.decrementOpenModalCount);

  useEffect(() => {
    const onOpen = () => setOpen(true);
    window.addEventListener("fvp:open-subtitle-review", onOpen);
    return () => window.removeEventListener("fvp:open-subtitle-review", onOpen);
  }, []);
  useEffect(() => {
    if (!open) return;
    inc();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        setOpen(false);
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => {
      dec();
      window.removeEventListener("keydown", onKey, true);
    };
  }, [open, inc, dec]);

  const shown = useMemo(
    () => flags.filter((f) => (filter === "all" ? true : filter === "masked" ? !f.allowed : f.allowed)),
    [flags, filter],
  );
  if (!open) return null;

  const masked = flags.filter((f) => !f.allowed).length;
  const toggle = (f: SubtitleFlag) =>
    useAppStore.setState((s) => ({ subtitleAllows: toggleAllow(s.subtitleAllows, f) }));
  const reasonLabel = (f: SubtitleFlag) =>
    f.reason === "muted" ? "under a muted snip" : f.category === "blasphemy-possible" ? "God (review)" : f.category ?? "word list";

  return (
    <div className="fixed inset-0 bg-black/60 z-[55] flex items-center justify-center p-6" onClick={() => setOpen(false)}>
      <div
        className="bg-fvp-surface border border-fvp-border rounded-lg shadow-xl w-[46rem] max-w-full max-h-full flex flex-col text-xs text-fvp-text"
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => e.stopPropagation()}
      >
        <div className="p-4 border-b border-fvp-border">
          <div className="text-base font-semibold">Masked subtitle words</div>
          <div className="text-fvp-muted mt-1">
            {masked} masked, {flags.length - masked} allowed. Listed words and words spoken while a snip mutes
            the audio are shown as <span className="font-mono">*****</span>. Allow a word to let it through;
            your choices are saved in the profile and also work with a similar subtitle file.
          </div>
          <div className="flex gap-1 mt-3">
            {(["all", "masked", "allowed"] as const).map((k) => (
              <button
                key={k}
                onClick={() => setFilter(k)}
                className={clsx(
                  "px-2 py-0.5 rounded border cursor-pointer capitalize",
                  filter === k ? "border-fvp-accent text-fvp-text bg-fvp-accent/15" : "border-fvp-border text-fvp-muted hover:bg-fvp-surface2",
                )}
              >
                {k}
              </button>
            ))}
          </div>
        </div>
        <div className="overflow-y-auto flex-1 min-h-0">
          {shown.length === 0 && <div className="p-4 text-fvp-muted">Nothing here.</div>}
          {shown.map((f) => {
            const text = (entries[f.entryIndex]?.text ?? "").replace(/<[^>]*>|\{[^}]*\}/g, (m) => " ".repeat(m.length));
            return (
              <div key={f.key} className="flex items-start gap-3 px-4 py-2 border-b border-fvp-border/50 hover:bg-fvp-surface2/50">
                <button
                  onClick={() => void playback.seek(Math.max(0, f.ms / 1000 - 1.5)).catch(() => {})}
                  className="font-mono text-fvp-accent hover:underline cursor-pointer shrink-0 w-16 text-left pt-0.5"
                  title="Jump to this line"
                >
                  {formatTime(f.ms / 1000)}
                </button>
                <div className="flex-1 min-w-0">
                  <div className="whitespace-pre-wrap leading-relaxed">
                    {text.slice(0, f.start).trimStart()}
                    <mark
                      className={clsx(
                        "px-0.5 rounded",
                        f.allowed ? "bg-fvp-ok/20 text-fvp-text" : "bg-fvp-err/25 text-fvp-text",
                      )}
                    >
                      {text.slice(f.start, f.end)}
                    </mark>
                    {text.slice(f.end).trimEnd()}
                  </div>
                  <div className="text-[10px] text-fvp-muted mt-0.5">{reasonLabel(f)}</div>
                </div>
                <div className="flex shrink-0 rounded border border-fvp-border overflow-hidden">
                  <button
                    onClick={() => f.allowed && toggle(f)}
                    className={clsx("px-2 py-1 cursor-pointer", !f.allowed ? "bg-fvp-err/25 text-fvp-text" : "text-fvp-muted hover:bg-fvp-surface2")}
                    aria-pressed={!f.allowed}
                  >
                    Mask
                  </button>
                  <button
                    onClick={() => !f.allowed && toggle(f)}
                    className={clsx("px-2 py-1 cursor-pointer border-l border-fvp-border", f.allowed ? "bg-fvp-ok/20 text-fvp-text" : "text-fvp-muted hover:bg-fvp-surface2")}
                    aria-pressed={f.allowed}
                  >
                    Allow
                  </button>
                </div>
              </div>
            );
          })}
        </div>
        <div className="p-3 border-t border-fvp-border flex justify-end">
          <button
            onClick={() => setOpen(false)}
            className="px-3 py-1.5 rounded bg-fvp-accent text-white hover:opacity-90 cursor-pointer"
          >
            Done
          </button>
        </div>
      </div>
    </div>
  );
}
