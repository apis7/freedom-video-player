import { useEffect, useRef, useState } from "react";
import clsx from "clsx";
import { useAppStore } from "../../state/appStore";

interface Props {
  onClose: () => void;
}

interface WishItem {
  id: string;
  text: string;
  done: boolean;
  addedAt: number;
}

const STORAGE_KEY = "fvp:wishlist";

function load(): WishItem[] {
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    const parsed = raw ? (JSON.parse(raw) as WishItem[]) : [];
    return Array.isArray(parsed) ? parsed.filter((x) => x && typeof x.text === "string") : [];
  } catch {
    return [];
  }
}

/**
 * Library Tools → Wishlist. A checklist of movies to get. Type + Enter to
 * add; tick when you've got it; double-click to edit; × to remove.
 * Autosaves on every change (localStorage — stays on this machine, like
 * Freeform Notes).
 */
export function WishlistModal({ onClose }: Props) {
  const inc = useAppStore((s) => s.incrementOpenModalCount);
  const dec = useAppStore((s) => s.decrementOpenModalCount);
  const [items, setItems] = useState<WishItem[]>(load);
  const [draft, setDraft] = useState("");
  const [editing, setEditing] = useState<string | null>(null);
  const [editText, setEditText] = useState("");
  const first = useRef(true);

  useEffect(() => {
    inc();
    return () => dec();
  }, [inc, dec]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !editing) {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose, editing]);

  // Autosave on every change.
  useEffect(() => {
    if (first.current) {
      first.current = false;
      return;
    }
    try {
      window.localStorage.setItem(STORAGE_KEY, JSON.stringify(items));
    } catch {
      // quota / private mode — keep the in-memory list
    }
  }, [items]);

  const add = () => {
    const text = draft.trim();
    if (!text) return;
    const dup = items.find((x) => x.text.toLowerCase() === text.toLowerCase());
    if (dup) {
      useAppStore.getState().showToast(`"${dup.text}" is already on the wishlist.`, "info", 2500);
      return;
    }
    setItems((xs) => [
      { id: crypto.randomUUID(), text: text.slice(0, 200), done: false, addedAt: Date.now() },
      ...xs,
    ]);
    setDraft("");
  };
  const toggle = (id: string) => setItems((xs) => xs.map((x) => (x.id === id ? { ...x, done: !x.done } : x)));
  const remove = (id: string) => setItems((xs) => xs.filter((x) => x.id !== id));
  const commitEdit = () => {
    const text = editText.trim();
    if (editing) {
      setItems((xs) =>
        text ? xs.map((x) => (x.id === editing ? { ...x, text: text.slice(0, 200) } : x)) : xs.filter((x) => x.id !== editing),
      );
    }
    setEditing(null);
  };

  const open = items.filter((x) => !x.done);
  const got = items.filter((x) => x.done);

  const row = (x: WishItem) => (
    <li key={x.id} className="group flex items-center gap-2 px-2 py-1 rounded hover:bg-fvp-surface2/50">
      <input
        type="checkbox"
        checked={x.done}
        onChange={() => toggle(x.id)}
        className="accent-fvp-accent shrink-0"
        title={x.done ? "Mark as still wanted" : "Got it"}
      />
      {editing === x.id ? (
        <input
          autoFocus
          value={editText}
          onChange={(e) => setEditText(e.target.value)}
          onBlur={commitEdit}
          onKeyDown={(e) => {
            if (e.key === "Enter") commitEdit();
            if (e.key === "Escape") {
              e.stopPropagation();
              setEditing(null);
            }
          }}
          className="flex-1 bg-fvp-bg border border-fvp-accent rounded px-1.5 py-0.5 text-xs text-fvp-text outline-none"
        />
      ) : (
        <span
          onDoubleClick={() => {
            setEditing(x.id);
            setEditText(x.text);
          }}
          className={clsx(
            "flex-1 min-w-0 truncate text-xs cursor-text",
            x.done ? "line-through text-fvp-muted" : "text-fvp-text",
          )}
          title="Double-click to edit"
        >
          {x.text}
        </span>
      )}
      <button
        onClick={() => remove(x.id)}
        className="text-fvp-muted hover:text-fvp-err text-xs opacity-0 group-hover:opacity-100 px-1"
        title="Remove"
      >
        ✕
      </button>
    </li>
  );

  return (
    <div className="fixed inset-0 bg-black/60 z-[55] flex items-center justify-center p-6" onClick={onClose}>
      <div
        className="bg-fvp-surface border border-fvp-border rounded-lg shadow-2xl p-5 w-full max-w-lg h-[75vh] flex flex-col"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center justify-between mb-3">
          <div>
            <h3 className="text-sm font-semibold text-fvp-text">Wishlist</h3>
            <p className="text-[11px] text-fvp-muted mt-0.5">
              Movies to get. Tick them off as you get them. Autosaves; stays on this machine.
            </p>
          </div>
          <button onClick={onClose} className="text-fvp-muted hover:text-fvp-text text-sm" title="Close (Esc)">
            ✕
          </button>
        </div>

        <div className="flex gap-2 mb-3">
          <input
            autoFocus
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                add();
              }
            }}
            placeholder="Add a movie… (e.g. No 2012)  — Enter to add"
            className="flex-1 bg-fvp-bg border border-fvp-border focus:border-fvp-accent rounded px-2 py-1.5 text-sm text-fvp-text outline-none"
          />
          <button
            onClick={add}
            disabled={!draft.trim()}
            className="px-3 py-1.5 rounded text-xs bg-fvp-accent text-white hover:opacity-90 disabled:opacity-30"
          >
            Add
          </button>
        </div>

        <div className="flex-1 overflow-y-auto -mx-2">
          {items.length === 0 && (
            <div className="text-[11px] text-fvp-muted text-center py-10">Nothing on the wishlist yet.</div>
          )}
          <ul>{open.map(row)}</ul>
          {got.length > 0 && (
            <>
              <div className="flex items-center justify-between px-2 mt-3 mb-1">
                <span className="text-[10px] uppercase tracking-wider text-fvp-muted">Got it ({got.length})</span>
                <button
                  onClick={() => setItems((xs) => xs.filter((x) => !x.done))}
                  className="text-[10px] text-fvp-muted hover:text-fvp-text"
                  title="Remove all ticked items"
                >
                  Clear ticked
                </button>
              </div>
              <ul>{got.map(row)}</ul>
            </>
          )}
        </div>

        <div className="pt-2 mt-2 border-t border-fvp-border text-[10px] text-fvp-muted flex justify-between">
          <span>
            {open.length} to get{got.length ? ` · ${got.length} got` : ""}
          </span>
          <span>Double-click an item to edit</span>
        </div>
      </div>
    </div>
  );
}
