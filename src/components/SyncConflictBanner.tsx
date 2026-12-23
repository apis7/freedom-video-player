import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

/**
 * Persistent banner for a library sync conflict: another device (or the
 * TV gateway) updated the shared library copy while this PC has changes
 * that haven't synced. This PC stops syncing for the rest of the session
 * and loads the shared copy on next launch (its own copy is backed up
 * first). Shown in every mode; never auto-dismisses — only the X hides it.
 */
export function SyncConflictBanner() {
  const [show, setShow] = useState(false);

  useEffect(() => {
    let cancelled = false;
    // Event may have fired before this mounted (window reload).
    invoke<boolean>("library_sync_conflict")
      .then((pending) => {
        if (!cancelled && pending) setShow(true);
      })
      .catch(() => {});
    const unlisten = listen("library-sync-conflict", () => setShow(true));
    return () => {
      cancelled = true;
      void unlisten.then((f) => f());
    };
  }, []);

  if (!show) return null;

  return (
    <div
      role="alert"
      className="fixed bottom-12 left-1/2 -translate-x-1/2 z-50 max-w-[560px] rounded-lg border-2 border-fvp-warn bg-fvp-surface text-fvp-text shadow-2xl px-4 py-3 flex items-start gap-3"
    >
      <div className="text-sm leading-snug">
        Another device updated the shared library. Changes you make on this
        PC now won't sync — restart FVP to load the latest. (Your changes are
        kept in a backup.)
      </div>
      <button
        type="button"
        className="text-fvp-muted hover:text-fvp-text text-lg leading-none"
        title="Hide"
        onClick={() => setShow(false)}
      >
        ×
      </button>
    </div>
  );
}
