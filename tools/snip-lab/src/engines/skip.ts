import type { SnipEngine } from "./types";

/** Baseline: jump to the snip's end (what FVP does today). */
export const skipEngine: SnipEngine = {
  type: "skip",
  label: "Skip (baseline)",
  description: "Seeks past the snip — what FVP currently does for audio-replace. Use it to compare.",
  fields: [],
  tick(snips, pb, ctx) {
    if (pb.paused) return;
    for (const s of snips) {
      if (pb.posS >= s.startS && pb.posS < s.endS - 0.05) {
        ctx.log(`skip ${s.startS.toFixed(2)}→${s.endS.toFixed(2)}`);
        void ctx.seek(s.endS);
        return;
      }
    }
  },
  reset() {},
};
