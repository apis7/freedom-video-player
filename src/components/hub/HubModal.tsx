import { useEffect, type ReactNode } from "react";
import { useAppStore } from "../../state/appStore";

/** Shared frame for the FVP Hub dialogs: dimmed backdrop, Esc / click-out
 *  to close, and the open-modal count that pauses the app's hotkeys. */
export function HubModal({
  title,
  onClose,
  children,
  width = "w-[560px]",
}: {
  title: string;
  onClose: () => void;
  children: ReactNode;
  width?: string;
}) {
  const inc = useAppStore((s) => s.incrementOpenModalCount);
  const dec = useAppStore((s) => s.decrementOpenModalCount);

  useEffect(() => {
    inc();
    return () => dec();
  }, [inc, dec]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [onClose]);

  return (
    <div className="fixed inset-0 bg-black/60 z-50 flex items-center justify-center" onMouseDown={onClose}>
      <div
        role="dialog"
        aria-label={title}
        className={`bg-fvp-surface border border-fvp-border rounded-lg shadow-2xl p-5 max-w-[92vw] max-h-[88vh] flex flex-col ${width}`}
        onMouseDown={(e) => e.stopPropagation()}
      >
        <div className="flex items-start justify-between gap-3 mb-3">
          <h2 className="text-sm font-semibold text-fvp-text">{title}</h2>
          <button onClick={onClose} className="text-fvp-muted hover:text-fvp-text text-sm" title="Close (Esc)" aria-label="Close">
            ✕
          </button>
        </div>
        {children}
      </div>
    </div>
  );
}

export const btnPrimary =
  "px-3 py-1.5 bg-fvp-accent text-white text-xs rounded hover:opacity-90 disabled:opacity-50 disabled:cursor-default";
export const btnSecondary =
  "px-3 py-1.5 bg-fvp-surface2 hover:bg-fvp-border text-fvp-text text-xs rounded disabled:opacity-50 disabled:cursor-default";
export const inputCls =
  "bg-fvp-bg border border-fvp-border focus:border-fvp-accent rounded px-2.5 py-1.5 text-sm text-fvp-text outline-none";
