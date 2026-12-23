import { useEffect, useRef } from "react";
import { useAppStore } from "../state/appStore";
import { useDialogQueue } from "../utils/confirmDialog";

/**
 * Renders askConfirm() / showNotice() requests as FVP-themed dialogs, one at
 * a time (queued). Sits above every other modal.
 *
 * Keys: Esc = Cancel. Enter = the focused button if one of ours has focus,
 * else the friendly default — OK normally, Cancel for destructive confirms
 * (spec: "Enter activates the primary (friendly) action"). Destructive OK
 * buttons are de-emphasised and Cancel gets the initial focus.
 */
export function DialogHost() {
  const current = useDialogQueue((s) => s.queue[0]);
  const finish = useDialogQueue((s) => s.finish);
  const okRef = useRef<HTMLButtonElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const inc = useAppStore((s) => s.incrementOpenModalCount);
  const dec = useAppStore((s) => s.decrementOpenModalCount);

  useEffect(() => {
    if (!current) return;
    inc();
    const destructive = current.kind === "confirm" && current.destructive;
    (destructive ? cancelRef.current : okRef.current)?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        finish(current.id, false);
        return;
      }
      if (e.key === "Enter") {
        e.preventDefault();
        e.stopPropagation();
        if (e.repeat) return; // a held Enter must not answer the next queued dialog
        const focused = document.activeElement;
        if (focused === cancelRef.current && cancelRef.current) finish(current.id, false);
        else if (focused === okRef.current && okRef.current) finish(current.id, true);
        else finish(current.id, !destructive);
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("keydown", onKey, true);
      dec();
    };
  }, [current, finish, inc, dec]);

  if (!current) return null;
  const destructive = current.kind === "confirm" && current.destructive;
  const toneText =
    current.tone === "error" ? "text-fvp-err" : current.tone === "warning" ? "text-fvp-warn" : "text-fvp-text";
  const primaryBtn =
    "px-3 py-1.5 bg-fvp-accent hover:opacity-90 text-white rounded outline-none focus:ring-2 focus:ring-fvp-accent/50";
  const quietBtn = "px-3 py-1.5 text-fvp-text hover:bg-fvp-surface2 rounded outline-none focus:ring-2 focus:ring-fvp-accent/50";
  const destructiveBtn =
    "px-3 py-1.5 text-fvp-err/90 hover:bg-fvp-surface2 rounded outline-none focus:ring-2 focus:ring-fvp-err/40";

  return (
    <div
      className="fixed inset-0 z-[200] flex items-center justify-center bg-black/60"
      onMouseDown={(e) => e.stopPropagation()}
      onClick={() => finish(current.id, false)}
    >
      <div
        role={current.kind === "confirm" ? "alertdialog" : "dialog"}
        aria-modal="true"
        aria-label={current.title}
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
              ref={cancelRef}
              onClick={() => finish(current.id, false)}
              className={destructive ? primaryBtn : quietBtn}
            >
              {current.cancelLabel}
            </button>
          )}
          <button
            ref={okRef}
            onClick={() => finish(current.id, true)}
            className={destructive ? destructiveBtn : primaryBtn}
          >
            {current.okLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
