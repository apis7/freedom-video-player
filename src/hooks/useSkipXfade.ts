import { useEffect, useMemo } from "react";
import { useAppStore } from "../state/appStore";
import { skipXfadeEngine } from "../utils/skipXfadeEngine";
import type { Snip } from "../ipc/types";

/** Snips in play right now: Creator → the working draft; Player → every
 *  active detected profile. Mirrors useProfileApplication. */
function activeSnips(): Snip[] {
  const s = useAppStore.getState();
  if (s.mode === "creator") return s.snips;
  if (s.mode === "player") {
    return s.detectedProfiles.filter((p) => p.active).flatMap((p) => p.profile.payload.snips);
  }
  return [];
}

/**
 * Pre-cuts the outgoing audio tails for skip snips marked "XFade audio"
 * whenever the skip set / file changes. The crossfade itself is fired by
 * the apply engine (useProfileApplication) at the moment of the skip.
 */
export function useSkipXfade() {
  const currentFile = useAppStore((s) => s.currentFile);
  const duration = useAppStore((s) => s.duration);
  const mode = useAppStore((s) => s.mode);
  const creatorSnips = useAppStore((s) => s.snips);
  const detected = useAppStore((s) => s.detectedProfiles);

  // Only skip ranges (and their xfade flag) matter.
  const signature = useMemo(() => {
    const skips = activeSnips().filter((x) => x.action.type === "skip");
    if (!skips.some((x) => x.action.type === "skip" && x.action.xfade_audio)) return "none";
    return JSON.stringify(
      skips.map((x) => [x.start_ms, x.end_ms, x.action.type === "skip" && !!x.action.xfade_audio]),
    );
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [mode, creatorSnips, detected]);

  useEffect(() => {
    skipXfadeEngine.reset();
  }, [currentFile]);

  useEffect(() => {
    if (!currentFile || duration <= 0) return;
    const t = window.setTimeout(() => {
      void skipXfadeEngine.prepare(activeSnips(), currentFile, duration);
    }, 400);
    return () => window.clearTimeout(t);
  }, [signature, currentFile, duration]);

  useEffect(() => () => skipXfadeEngine.reset(), []);
}
