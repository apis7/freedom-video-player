import { useEffect, useState } from "react";
import { useAppStore } from "../state/appStore";
import { setColorEq, resetColorEq, type EqKind } from "../controller/playerAdjust";

/**
 * Colour-adjustment panel (Video → Colour adjustments…). Four sliders
 * (brightness / contrast / gamma / saturation), each -100..100, wired live
 * to libmpv's colour equalizer. Mounted always; opens on `fvp:open-color`.
 */
const FIELDS: { key: EqKind; label: string }[] = [
  { key: "brightness", label: "Brightness" },
  { key: "contrast", label: "Contrast" },
  { key: "gamma", label: "Gamma" },
  { key: "saturation", label: "Saturation" },
];

export function ColorAdjustPanel() {
  const [open, setOpen] = useState(false);
  const eq = useAppStore((s) => s.colorEq);

  useEffect(() => {
    const onOpen = () => {
      if (!useAppStore.getState().currentFile) return;
      setOpen(true);
    };
    window.addEventListener("fvp:open-color", onOpen as EventListener);
    return () => window.removeEventListener("fvp:open-color", onOpen as EventListener);
  }, []);

  if (!open) return null;

  return (
    <div className="fixed bottom-16 right-4 z-[70] w-64 bg-fvp-surface border border-fvp-border rounded-lg shadow-2xl p-3">
      <div className="flex items-center justify-between mb-2">
        <span className="text-sm text-fvp-text font-medium">Colour adjustments</span>
        <button
          onClick={() => setOpen(false)}
          className="text-fvp-muted hover:text-fvp-text text-xs px-1"
          title="Close"
        >
          ✕
        </button>
      </div>
      {FIELDS.map(({ key, label }) => (
        <div key={key} className="mb-2">
          <div className="flex justify-between text-[11px] text-fvp-muted mb-0.5">
            <span>{label}</span>
            <span className="font-mono">{eq[key]}</span>
          </div>
          <input
            type="range"
            min={-100}
            max={100}
            value={eq[key]}
            onChange={(e) => setColorEq(key, Number(e.target.value))}
            className="w-full accent-fvp-accent"
          />
        </div>
      ))}
      <div className="flex justify-end mt-1">
        <button
          onClick={() => resetColorEq()}
          className="px-2 py-1 text-[11px] rounded text-fvp-muted hover:bg-fvp-surface2 border border-fvp-border"
        >
          Reset
        </button>
      </div>
    </div>
  );
}
