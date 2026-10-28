import { useEffect, useRef, useState } from "react";
import { getRecentEntries, type RecentEntry } from "../utils/recentFiles";
import { openVideoPath } from "../utils/openFileFlow";

const MAX_AGE_DAYS = 10;
const MAX_ENTRIES = 5;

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
  return days === 1 ? "yesterday" : `${days} days ago`;
}

/** "Recents" button for the empty Player screen: lists up to 5 files
 *  played in the last 10 days; clicking one opens it. */
export function RecentsButton() {
  const [open, setOpen] = useState(false);
  const [entries, setEntries] = useState<RecentEntry[]>(() =>
    getRecentEntries(MAX_AGE_DAYS, MAX_ENTRIES),
  );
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
          setEntries(getRecentEntries(MAX_AGE_DAYS, MAX_ENTRIES));
          setOpen((o) => !o);
        }}
        className="px-4 py-2 text-sm rounded border border-fvp-border text-fvp-text hover:bg-white/5 disabled:opacity-40 disabled:cursor-default disabled:hover:bg-transparent"
        title={empty ? `Nothing played in the last ${MAX_AGE_DAYS} days` : "Recently played"}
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
                void openVideoPath(e.path);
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
