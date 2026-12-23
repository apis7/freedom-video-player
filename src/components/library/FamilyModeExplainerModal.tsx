import { useEffect } from "react";
import { useAppStore } from "../../state/appStore";

/** "How Family Mode works" popup. Opened from Settings → Family-View PIN
 *  ("How Family Mode works") and from the Library header's 🛡 button when
 *  no PIN is set. Pass `onGoToSettings` to show an "Open Settings" button
 *  (not needed when already in Settings). Esc / Enter close it. */
export function FamilyModeExplainerModal({
  onClose,
  onGoToSettings,
}: {
  onClose: () => void;
  onGoToSettings?: () => void;
}) {
  const inc = useAppStore((s) => s.incrementOpenModalCount);
  const dec = useAppStore((s) => s.decrementOpenModalCount);
  useEffect(() => {
    inc();
    return () => dec();
  }, [inc, dec]);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" || e.key === "Enter") {
        const t = e.target as HTMLElement | null;
        if (e.key === "Enter" && t && t.tagName === "BUTTON") return;
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);
  return (
    <div
      className="fixed inset-0 bg-black/70 z-[70] flex items-center justify-center"
      onClick={onClose}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby="family-explainer-title"
        className="bg-fvp-surface border border-fvp-border rounded-lg shadow-2xl max-w-md w-full"
        onClick={(e) => e.stopPropagation()}
      >
        <header className="px-5 py-3 border-b border-fvp-border flex items-center gap-3">
          <div className="w-9 h-9 rounded-full bg-fvp-ok/20 border border-fvp-ok/60 flex items-center justify-center text-fvp-ok text-xl">
            🛡
          </div>
          <div id="family-explainer-title" className="text-sm font-semibold text-fvp-text">
            How Family Mode works
          </div>
        </header>
        <div className="px-5 py-4 text-xs text-fvp-text space-y-2">
          <p>
            <strong>Family Mode</strong> hides every movie, collection,
            and series flagged "Non-family-friendly" — kids browsing the
            library only see what's appropriate. Filters, search,
            Roulette, Suggestions, Auto-detect series and the per-scope
            views (All Movies, Collections, Series) all respect it.
          </p>
          <p>
            Flag titles by right-clicking a movie (or a selection, a
            collection or a series) → Non-family-friendly.
          </p>
          <p className="font-semibold">To set it up:</p>
          <ol className="list-decimal pl-5 space-y-1">
            <li>Settings → Family-View PIN → Set a PIN (4 digits).</li>
            <li>Tick "Enable Family View capability".</li>
            <li>
              In the Library header, click 🛡 to turn Family Mode on.
            </li>
          </ol>
          <p className="text-fvp-muted">
            Turning it off needs the PIN, so it actually sticks. The PIN
            is a speed-bump for kids, not a hardened lock.
          </p>
        </div>
        <footer className="px-5 py-3 border-t border-fvp-border flex gap-2 justify-end">
          <button
            onClick={onClose}
            autoFocus={!onGoToSettings}
            className={
              onGoToSettings
                ? "px-3 py-1.5 text-xs text-fvp-text hover:bg-fvp-surface2 rounded"
                : "px-4 py-1.5 text-xs bg-fvp-accent text-white rounded hover:opacity-90"
            }
          >
            {onGoToSettings ? "Cancel" : "Got it"}
          </button>
          {onGoToSettings && (
            <button
              onClick={onGoToSettings}
              autoFocus
              className="px-4 py-1.5 text-xs bg-fvp-accent text-white rounded hover:opacity-90"
            >
              Open Settings
            </button>
          )}
        </footer>
      </div>
    </div>
  );
}
