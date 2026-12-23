import { useEffect, useRef, useState } from "react";
import { getRecentEntries, type RecentEntry, type RecentsList } from "../utils/recentFiles";
import { openVideoPath } from "../utils/openFileFlow";
import { guardUnsavedBeforeOpen } from "../utils/unsavedWork";

const MAX_ENTRIES = 5;

/** Per-list settings: how far back to look, and how to open an entry. */
const CONFIG: Record<RecentsList, { days: number; ageText: string; verb: string }> = {
  player: { days: 10, ageText: "10 days", verb: "played" },
  creator: { days: 90, ageText: "3 months", verb: "edited in the Profile Creator" },
};

function basename(p: string): string {
  return p.split(/[\\/]/).pop() ?? p;
}

function ago(ts: number): string {
  const mins = Math.round((Date.now() - ts) / 60000);
  if (mins < 1) return "just now";
  if (mins < 60) return `${mins} min ago`;
  const hrs = Math.round(mins / 60);
  if (hrs < 24) return `${hrs} hr ago`;
  const days = Math.round(hrs / 24);
  if (days === 1) return "yesterday";
  if (days < 14) return `${days} days ago`;
  const weeks = Math.round(days / 7);
  return weeks < 9 ? `${weeks} weeks ago` : `${Math.round(days / 30)} months ago`;
}

/** "Recents" button for an empty screen: up to 5 recent files from the
 *  given list. Player: last 10 days, opens in the Player. Creator: last
 *  3 months, opens in the Profile Creator (paused). */
export function RecentsButton({ list = "player" }: { list?: RecentsList }) {
  const cfg = CONFIG[list];
  const load = () => getRecentEntries(cfg.days, MAX_ENTRIES, list);
  const [open, setOpen] = useState(false);
  const [entries, setEntries] = useState<RecentEntry[]>(load);
  const rootRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (!rootRef.current?.contains(e.target as Node)) setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(false);
    };
    window.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKey);
    };
  }, [open]);

  const empty = entries.length === 0;

  return (
    <div ref={rootRef} className="relative mt-3 flex flex-col items-center">
      <button
        disabled={empty}
        onClick={() => {
          setEntries(load());
          setOpen((o) => !o);
        }}
        className="px-4 py-2 text-sm rounded border border-fvp-border text-fvp-text hover:bg-white/5 disabled:opacity-40 disabled:cursor-default disabled:hover:bg-transparent"
        title={empty ? `Nothing ${cfg.verb} in the last ${cfg.ageText}` : `Recently ${cfg.verb}`}
      >
        Recents {open ? "▴" : "▾"}
      </button>
      {open && !empty && (
        <div className="absolute top-full mt-2 w-96 max-w-[80vw] rounded border border-fvp-border bg-fvp-surface2 shadow-lg py-1 z-20 text-left">
          {entries.map((e) => (
            <button
              key={e.path}
              onClick={() => {
                setOpen(false);
                void guardUnsavedBeforeOpen(e.path).then((ok) => {
                  if (!ok) return;
                  void openVideoPath(
                    e.path,
                    list === "creator" ? { targetMode: "creator", autoPlay: false } : {},
                  );
                });
              }}
              title={e.path}
              className="w-full px-3 py-2 flex items-baseline gap-3 hover:bg-white/10 text-left"
            >
              <span className="flex-1 truncate text-fvp-text text-sm">{basename(e.path)}</span>
              <span className="shrink-0 text-xs text-fvp-muted">{ago(e.ts)}</span>
            </button>
          ))}
        </div>
      )}
    </div>
  );
}
