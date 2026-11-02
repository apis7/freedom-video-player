import { useEffect, useRef, useState } from "react";
import { useAppStore } from "../state/appStore";
import { CATEGORY_COLOR, DEFAULT_CATEGORIES } from "../state/categories";

const fmt = (ms: number) => {
  const t = Math.max(0, Math.floor(ms / 1000));
  const h = Math.floor(t / 3600);
  const m = Math.floor((t % 3600) / 60);
  const s = t % 60;
  return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}` : `${m}:${String(s).padStart(2, "0")}`;
};

/**
 * "Categorize this snip?" reminder for the Profile Creator.
 *
 * Fires when the user clicks AWAY from a snip they created THIS SESSION
 * that still has no category (profiles can't be saved with uncategorized
 * snips). Shows every category as a one-click button plus "+ New"; a click
 * assigns it and closes instantly. "Skip for now" closes it and never asks
 * about that snip again. Snips loaded from a file, or created by AutoSnip
 * (which assigns categories), never trigger it.
 */
export function CategorizePrompt() {
  const [snipId, setSnipId] = useState<string | null>(null);
  const createdThisSession = useRef(new Set<string>());
  const skipped = useRef(new Set<string>());
  const fileRef = useRef<string | null>(null);

  // Track new snips + watch for "deselected while uncategorized".
  useEffect(() => {
    const st0 = useAppStore.getState();
    fileRef.current = st0.currentFile;
    return useAppStore.subscribe((s, prev) => {
      if (s.currentFile !== fileRef.current) {
        // New file: snips that appear now are LOADED, not created.
        fileRef.current = s.currentFile;
        createdThisSession.current.clear();
        skipped.current.clear();
        setSnipId(null);
        return;
      }
      if (s.snips !== prev.snips && s.snips.length > prev.snips.length && s.mode === "creator") {
        const before = new Set(prev.snips.map((x) => x.id));
        // Only single, user-made additions (drag-create / add-at-playhead),
        // not bulk loads (drafts, profile loads, AutoSnip batches).
        const added = s.snips.filter((x) => !before.has(x.id));
        if (added.length === 1 && added[0]!.categories.length === 0) {
          createdThisSession.current.add(added[0]!.id);
        }
      }
      if (s.selectedSnipId !== prev.selectedSnipId && prev.selectedSnipId) {
        const left = prev.selectedSnipId;
        const sn = s.snips.find((x) => x.id === left);
        if (
          sn &&
          sn.categories.length === 0 &&
          createdThisSession.current.has(left) &&
          !skipped.current.has(left) &&
          s.mode === "creator" &&
          s.openModalCount === 0
        ) {
          setSnipId(left);
        }
      }
    });
  }, []);

  const snips = useAppStore((s) => s.snips);
  const custom = useAppStore((s) => s.customCategories);
  const inc = useAppStore((s) => s.incrementOpenModalCount);
  const dec = useAppStore((s) => s.decrementOpenModalCount);
  const [adding, setAdding] = useState(false);
  const [newName, setNewName] = useState("");
  const snip = snipId ? snips.find((x) => x.id === snipId) : undefined;

  useEffect(() => {
    if (!snip) return;
    inc();
    return () => dec();
  }, [snip?.id, inc, dec]); // eslint-disable-line react-hooks/exhaustive-deps

  // Esc = Skip, from anywhere (capture so Creator hotkeys don't also act).
  useEffect(() => {
    if (!snip) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || adding) return;
      e.stopPropagation();
      e.preventDefault();
      skipped.current.add(snip.id);
      setSnipId(null);
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [snip, adding]);

  // Snip deleted / categorized elsewhere → just close.
  useEffect(() => {
    if (snipId && (!snip || snip.categories.length > 0)) setSnipId(null);
  }, [snipId, snip]);

  if (!snip) return null;
  const uncategorizedCount = snips.filter((x) => x.categories.length === 0).length;
  const categories = [...DEFAULT_CATEGORIES, ...custom.filter((c) => !DEFAULT_CATEGORIES.includes(c))];

  const close = () => {
    setAdding(false);
    setNewName("");
    setSnipId(null);
  };
  const assign = (cat: string) => {
    const st = useAppStore.getState();
    st.commitToHistory();
    st.updateSnip(snip.id, { categories: [cat] });
    close();
  };
  const skip = () => {
    skipped.current.add(snip.id);
    close();
  };
  const addNew = () => {
    const name = newName.trim().slice(0, 60);
    if (!name) return;
    useAppStore.getState().addCustomCategory(name);
    assign(name);
  };

  return (
    <div className="fixed inset-0 z-[58] flex items-center justify-center bg-black/40" onClick={skip}>
      <div
        className="bg-fvp-surface border border-fvp-border rounded-lg shadow-2xl p-4 w-[440px] text-xs"
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.key === "Escape") {
            e.stopPropagation();
            skip();
          }
        }}
      >
        <div className="text-sm font-semibold text-fvp-text mb-1">Categorize this snip?</div>
        <div className="text-fvp-muted mb-3 leading-relaxed">
          The snip at <span className="text-fvp-text font-mono">{fmt(snip.start_ms)}–{fmt(snip.end_ms)}</span> has no
          category. You won&apos;t be able to save until all snips are categorized
          {uncategorizedCount > 1 ? ` (${uncategorizedCount} need one right now)` : ""}.
        </div>
        <div className="flex flex-wrap gap-1.5 mb-3">
          {categories.map((c) => (
            <button
              key={c}
              onClick={() => assign(c)}
              className="px-2 py-1 rounded border border-fvp-border text-fvp-text hover:brightness-125 flex items-center gap-1.5"
              style={{ background: `${CATEGORY_COLOR[c] ?? "#79c0ff"}33` }}
            >
              <span className="w-2 h-2 rounded-sm" style={{ background: CATEGORY_COLOR[c] ?? "#79c0ff" }} />
              {c}
            </button>
          ))}
          {adding ? (
            <input
              autoFocus
              value={newName}
              onChange={(e) => setNewName(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") addNew();
                if (e.key === "Escape") {
                  e.stopPropagation();
                  setAdding(false);
                }
              }}
              placeholder="new category, Enter"
              className="px-2 py-1 rounded border border-fvp-accent bg-fvp-bg text-fvp-text outline-none w-40"
            />
          ) : (
            <button
              onClick={() => setAdding(true)}
              className="px-2 py-1 rounded border border-dashed border-fvp-border text-fvp-muted hover:text-fvp-text"
            >
              + New category
            </button>
          )}
        </div>
        <div className="flex justify-end">
          <button onClick={skip} className="px-3 py-1.5 text-fvp-muted hover:text-fvp-text hover:bg-fvp-surface2 rounded">
            Skip for now
          </button>
        </div>
      </div>
    </div>
  );
}
