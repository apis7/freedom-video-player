import { useEffect, useRef } from "react";
import { useAppStore } from "../state/appStore";
import { useDialogQueue } from "../utils/confirmDialog";

/**
 * Renders askConfirm() / showNotice() requests as FVP-themed dialogs, one at
 * a time (queued). Enter = OK, Esc = Cancel. Sits above every other modal.
 */
export function DialogHost() {
  const current = useDialogQueue((s) => s.queue[0]);
  const finish = useDialogQueue((s) => s.finish);
  const okRef = useRef<HTMLButtonElement>(null);
  const inc = useAppStore((s) => s.incrementOpenModalCount);
  const dec = useAppStore((s) => s.decrementOpenModalCount);

  useEffect(() => {
    if (!current) return;
    inc();
    okRef.current?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" || e.key === "Enter") {
        e.preventDefault();
        e.stopPropagation();
        finish(current.id, e.key === "Enter");
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("keydown", onKey, true);
      dec();
    };
  }, [current, finish, inc, dec]);

  if (!current) return null;
  const toneText =
    current.tone === "error" ? "text-fvp-err" : current.tone === "warning" ? "text-fvp-warn" : "text-fvp-text";

  return (
    <div
      className="fixed inset-0 z-[200] flex items-center justify-center bg-black/60"
      onMouseDown={(e) => e.stopPropagation()}
      onClick={() => finish(current.id, false)}
    >
      <div
        className="bg-fvp-surface border border-fvp-border rounded-lg shadow-2xl p-5 min-w-[380px] max-w-[560px] text-xs"
        onClick={(e) => e.stopPropagation()}
      >
        <div className={`text-sm font-semibold mb-2 ${toneText}`}>{current.title}</div>
        <div className="text-fvp-text whitespace-pre-line break-words leading-relaxed mb-4 select-text">
          {current.message}
        </div>
        <div className="flex justify-end gap-2">
          {current.kind === "confirm" && (
            <button
              onClick={() => finish(current.id, false)}
              className="px-3 py-1.5 text-fvp-text hover:bg-fvp-surface2 rounded"
            >
              {current.cancelLabel}
            </button>
          )}
          <button
            ref={okRef}
            onClick={() => finish(current.id, true)}
            className="px-3 py-1.5 bg-fvp-accent hover:opacity-90 text-white rounded outline-none focus:ring-2 focus:ring-fvp-accent/50"
          >
            {current.okLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
