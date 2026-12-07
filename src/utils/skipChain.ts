import type { Snip } from "../ipc/types";

/** Skips closer together than this count as touching: a frame or so of
 *  gap (rounding, frame-snapped edges) must not flash on screen. */
export const SKIP_CHAIN_GAP_MS = 60;

/**
 * Where a skip that ends at `endMs` should really land: follow any skips
 * that touch or overlap it (start within SKIP_CHAIN_GAP_MS of the current
 * end) so a chain of adjacent skips is taken in ONE jump. Otherwise the
 * player lands on the boundary, shows a frame of the next hidden part, and
 * jumps again.
 */
export function skipChainEnd(snips: Snip[], endMs: number): number {
  const skips = snips
    .filter((s) => s.action.type === "skip" && s.end_ms > s.start_ms)
    .sort((a, b) => a.start_ms - b.start_ms);
  let end = endMs;
  let grew = true;
  while (grew) {
    grew = false;
    for (const s of skips) {
      if (s.start_ms <= end + SKIP_CHAIN_GAP_MS && s.end_ms > end) {
        end = s.end_ms;
        grew = true;
      }
    }
  }
  return end;
}
