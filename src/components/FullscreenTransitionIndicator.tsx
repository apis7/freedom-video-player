import { useEffect, useState } from "react";
import { useAppStore } from "../state/appStore";

// Must match INITIAL_HIDE_DELAY_MS in useChromeAutoHide so the rectangle
// meets the crop marks at the exact moment the chrome hides.
const BUILD_MS = 3000;

/**
 * Animated "controls are about to hide" indicator, fired when the user
 * enters fullscreen in Player Mode. Bottom-right: four static framing /
 * crop corner marks with a rectangle that expands from the centre outward.
 * When the rectangle grows to meet the corner marks (at BUILD_MS), the
 * useChromeAutoHide reducer hides all chrome and this indicator fades out.
 *
 * Wordless by design — the growing rectangle *is* the "3…2…1" countdown.
 *
 * Only the first frame of `fullscreen=true` triggers it (not keyboard exits
 * or re-entries mid-session).
 */
export function FullscreenTransitionIndicator() {
  const fullscreen = useAppStore((s) => s.fullscreen);
  const mode = useAppStore((s) => s.mode);
  const [active, setActive] = useState(false);

  useEffect(() => {
    if (!fullscreen || mode !== "player") return;
    setActive(true);
    const hide = window.setTimeout(() => setActive(false), BUILD_MS + 250);
    return () => window.clearTimeout(hide);
  }, [fullscreen, mode]);

  if (!active) return null;

  // 56×56 canvas. Corner marks sit on a 10..46 frame (36px square); the
  // expanding rectangle shares that frame and scales from a dot at the
  // centre (28,28) up to meet the marks.
  return (
    <div className="fixed bottom-6 right-6 z-[60] pointer-events-none animate-fs-pop">
      <div className="bg-black/70 rounded-lg p-2 shadow-2xl">
        <svg
          width={56}
          height={56}
          viewBox="0 0 56 56"
          fill="none"
          stroke="white"
          strokeWidth={2}
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          {/* Static framing / crop corner marks. */}
          <g opacity={0.9}>
            <path d="M10 19 V10 H19" />
            <path d="M37 10 H46 V19" />
            <path d="M46 37 V46 H37" />
            <path d="M19 46 H10 V37" />
          </g>
          {/* Rectangle that expands from the centre to meet the marks. */}
          <rect
            x={10}
            y={10}
            width={36}
            height={36}
            rx={2}
            stroke="white"
            fill="rgba(255,255,255,0.10)"
            style={{
              transformOrigin: "28px 28px",
              animation: `fvp-fs-expand ${BUILD_MS}ms cubic-bezier(0.4,0,0.2,1) forwards`,
            }}
          />
        </svg>
      </div>
      <style>{`
        @keyframes fvp-fs-expand {
          from { transform: scale(0.10); opacity: 0.35; }
          to   { transform: scale(1);   opacity: 1; }
        }
        .animate-fs-pop { animation: fvp-fs-pop 200ms ease-out; }
        @keyframes fvp-fs-pop {
          from { opacity: 0; transform: scale(0.85); }
          to   { opacity: 1; transform: scale(1); }
        }
      `}</style>
    </div>
  );
}
