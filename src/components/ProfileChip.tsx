import { useState } from "react";
import { useAppStore } from "../state/appStore";
import { keyLabel } from "../state/hotkeys";
import { useHubStore, hubHintDone, markHubHintDone } from "../state/hubStore";

/**
 * Top-right overlay in Player Mode. Always visible when a file is loaded —
 * shows a sensible state for "no profile" so the user can always click into
 * the ProfileSwitcher.
 */
export function ProfileChip() {
  const currentFile = useAppStore((s) => s.currentFile);
  const detected = useAppStore((s) => s.detectedProfiles);
  const abToggleOn = useAppStore((s) => s.abToggleOn);
  const setSwitcherOpen = useAppStore((s) => s.setSwitcherOpen);
  const scanPending = useAppStore((s) => s.profileScanPending);
  const hk = useAppStore((s) => s.customHotkeys);
  const [hintDone, setHintDone] = useState(hubHintDone);

  if (!currentFile) return null;

  const active = detected.filter((p) => p.active);

  let label: string;
  let variant: "off" | "none" | "active";
  if (!abToggleOn) {
    label = `Profile OFF (${keyLabel("ab-toggle", hk)})`;
    variant = "off";
  } else if (detected.length === 0) {
    label = "No profile";
    variant = "none";
  } else if (active.length === 0) {
    label = `${detected.length} available — none active`;
    variant = "none";
  } else if (active.length === 1) {
    const p = active[0]!;
    label = `Profile: ${p.profile.payload.metadata.name} v${p.profile.payload.metadata.version}`;
    variant = "active";
  } else {
    const names = active
      .slice(0, 2)
      .map((p) => p.profile.payload.metadata.name)
      .join(" + ");
    label = `Profile: ${names} (${active.length} active)`;
    variant = "active";
  }

  const styleByVariant = {
    off: "bg-fvp-err/80 text-white border-fvp-err",
    // "none" was neutral surface; promoted to red so the user can't miss
    // "this video has no profile / nothing active." Matches the safety
    // banner's color language.
    none: "bg-fvp-err/80 text-white border-fvp-err hover:bg-fvp-err",
    active: "bg-fvp-surface/85 text-fvp-text border-fvp-muted/60 hover:bg-fvp-accent hover:border-fvp-accent hover:text-white",
  } as const;

  // One-time, unobtrusive pointer to the Hub when no local profile matched.
  // Gone for good once used or closed.
  const showHint = !hintDone && !scanPending && detected.length === 0;
  const endHint = () => {
    markHubHintDone();
    setHintDone(true);
  };

  return (
    <>
    {showHint && (
      <div className="absolute bottom-12 right-3 z-20 flex items-center gap-1 px-2 py-1 rounded text-[11px] bg-fvp-surface/85 border border-fvp-border text-fvp-muted backdrop-blur-sm">
        <button
          className="hover:text-fvp-text"
          onClick={() => {
            endHint();
            useHubStore.getState().openFind();
          }}
          title="Look for shared profiles that fit this video"
        >
          Find profiles on the FVP Hub
        </button>
        <button className="ml-1 hover:text-fvp-text" onClick={endHint} title="Don’t show this again" aria-label="Dismiss">
          ✕
        </button>
      </div>
    )}
    <button
      onClick={() => setSwitcherOpen(true)}
      title={
        variant === "off"
          ? `Profile filter is off — press ${keyLabel("ab-toggle", hk)} to re-enable`
          : "Click to switch / stack profiles"
      }
      className={
        "absolute bottom-3 right-3 z-20 px-3 py-1.5 rounded text-xs font-medium backdrop-blur-sm shadow border " +
        styleByVariant[variant]
      }
    >
      {label}
    </button>
    </>
  );
}
