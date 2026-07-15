import { useEffect, useRef, useState } from "react";
import { useAppStore } from "../state/appStore";
import { playback } from "../ipc";

/**
 * "Go to time" dialog (Ctrl+G). Accepts hh:mm:ss, mm:ss, or a bare number of
 * seconds and seeks there. Mounted always; opens on the `fvp:open-goto`
 * window event dispatched by the hotkey / menu.
 */
export function GoToTimeModal() {
  const [open, setOpen] = useState(false);
  const [value, setValue] = useState("");
  const inputRef = useRef<HTMLInputElement>(null);
  const duration = useAppStore((s) => s.duration);

  useEffect(() => {
    const onOpen = () => {
      if (!useAppStore.getState().currentFile) return;
      setValue("");
      setOpen(true);
    };
    window.addEventListener("fvp:open-goto", onOpen as EventListener);
    return () => window.removeEventListener("fvp:open-goto", onOpen as EventListener);
  }, []);

  useEffect(() => {
    if (open) {
      // Modal is open → bump the modal count so global hotkeys back off.
      useAppStore.setState((s) => ({ openModalCount: s.openModalCount + 1 }));
      const t = window.setTimeout(() => inputRef.current?.focus(), 0);
      return () => {
        window.clearTimeout(t);
        useAppStore.setState((s) => ({ openModalCount: Math.max(0, s.openModalCount - 1) }));
      };
    }
    return undefined;
  }, [open]);

  if (!open) return null;

  const submit = () => {
    const secs = parseTime(value);
    if (secs !== null) {
      const clamped = duration > 0 ? Math.min(secs, duration) : secs;
      void playback.seek(Math.max(0, clamped)).catch(() => {});
    }
    setOpen(false);
  };

  return (
    <div
      className="fixed inset-0 z-[80] flex items-center justify-center bg-black/50"
      onClick={() => setOpen(false)}
    >
      <div
        className="bg-fvp-surface border border-fvp-border rounded-lg shadow-2xl p-4 w-72"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="text-sm text-fvp-text font-medium mb-2">Go to time</div>
        <input
          ref={inputRef}
          value={value}
          onChange={(e) => setValue(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") submit();
            if (e.key === "Escape") setOpen(false);
          }}
          placeholder="h:mm:ss, m:ss, or seconds"
          className="w-full bg-fvp-bg border border-fvp-border rounded px-2 py-1.5 text-sm text-fvp-text font-mono outline-none focus:border-fvp-accent"
        />
        <div className="flex justify-end gap-2 mt-3">
          <button
            onClick={() => setOpen(false)}
            className="px-3 py-1 text-xs rounded text-fvp-muted hover:bg-fvp-surface2"
          >
            Cancel
          </button>
          <button
            onClick={submit}
            className="px-3 py-1 text-xs rounded bg-fvp-accent text-white hover:opacity-90"
          >
            Go
          </button>
        </div>
      </div>
    </div>
  );
}

/** Parse "h:mm:ss" / "m:ss" / "ss" (with optional decimals) → seconds. */
function parseTime(raw: string): number | null {
  const s = raw.trim();
  if (!s) return null;
  const parts = s.split(":").map((p) => p.trim());
  if (parts.some((p) => p === "" || isNaN(Number(p)))) return null;
  const nums = parts.map(Number);
  if (nums.length === 1) return nums[0]!;
  if (nums.length === 2) return nums[0]! * 60 + nums[1]!;
  if (nums.length === 3) return nums[0]! * 3600 + nums[1]! * 60 + nums[2]!;
  return null;
}
