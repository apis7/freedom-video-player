import { useEffect, useState } from "react";
import clsx from "clsx";
import { useAppStore } from "../state/appStore";
import { CATEGORY_COLOR } from "../state/categories";

const ACTION_LABEL: Record<string, string> = {
  skip: "Skip",
  silence: "Silence",
  beep: "Beep",
  freeze_frame: "Freeze frame",
  audio_replace: "Audio replace",
  mute_dialogue: "Mute dialogue",
  audio_blur: "Audio blur",
  crop: "Crop",
};

const clock = (ms: number) => {
  const t = Math.max(0, Math.round(ms / 1000));
  const h = Math.floor(t / 3600);
  const m = Math.floor((t % 3600) / 60);
  const s = t % 60;
  return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}` : `${m}:${String(s).padStart(2, "0")}`;
};

/** Mark the profile complete: needs every snip categorized; clears the
 *  work stop; saves (silently if FVP knows where, else the Save dialog).
 *  If the save is cancelled or fails, completedAt and the work stop are
 *  rolled back. `onSaved` runs after a successful save that needed no
 *  dialog (the summary can be shown then). */
function markComplete(onSaved: () => void): void {
  const s = useAppStore.getState();
  if (!s.currentFile) return;
  if (s.snips.length === 0) {
    s.showToast("Add at least one snip before marking the profile complete.", "info");
    return;
  }
  const uncategorized = s.snips.filter((sn) => sn.categories.length === 0).length;
  if (uncategorized > 0) {
    s.showToast(
      `Can't mark complete: ${uncategorized} snip${uncategorized === 1 ? " has" : "s have"} no category yet.`,
      "error",
      6000,
    );
    // Same flow as Save → opens the "uncategorized snips" list.
    window.dispatchEvent(new CustomEvent("fvp:request-export"));
    return;
  }
  const prev = { completedAt: s.completedAt, workStopMs: s.workStopMs };
  const stamp = Math.floor(Date.now() / 1000);
  useAppStore.setState({ completedAt: stamp, workStopMs: null });
  const knownTarget = s.lastSavedPath ?? s.rememberedSaveTargets[s.currentFile] ?? null;
  const file = s.currentFile;
  const onResult = (ok: boolean) => {
    const now = useAppStore.getState();
    if (ok) {
      if (knownTarget) onSaved();
      return;
    }
    // Save cancelled / failed → not complete after all (only if nothing
    // else changed these meanwhile, e.g. a different file got opened).
    if (now.currentFile === file && now.completedAt === stamp) {
      useAppStore.setState({ completedAt: prev.completedAt, workStopMs: prev.workStopMs });
      now.showToast("Not marked complete — the profile wasn't saved.", "info", 3500);
    }
  };
  // Ctrl+S path: silent overwrite when the target is known, else Save dialog.
  window.dispatchEvent(new CustomEvent("fvp:request-export", { detail: { onResult } }));
  if (!knownTarget) {
    s.showToast("Marked complete — choose where to save it.", "info", 4000);
  }
}

/**
 * Creator toolbar button (next to Export). Not complete: "☐ Mark complete".
 * Complete: green "✓ Complete" badge — click for the summary popup, which
 * also has "Mark as not complete" at the bottom.
 */
export function ProfileCompleteButton({ hasFile }: { hasFile: boolean }) {
  const completedAt = useAppStore((s) => s.completedAt);
  const [showSummary, setShowSummary] = useState(false);

  if (completedAt == null) {
    return (
      <button
        disabled={!hasFile}
        onClick={() => markComplete(() => setShowSummary(true))}
        title={
          "Mark this profile 100% complete. All snips must be categorized. " +
          "Removes the work-stop marker and saves the profile. Click the green " +
          "badge afterwards to see a summary (or to un-mark it)."
        }
        className={clsx(
          "px-2 py-1 rounded text-xs",
          hasFile ? "text-fvp-text hover:bg-fvp-surface2 cursor-pointer" : "text-fvp-muted/60 cursor-not-allowed",
        )}
      >
        ☐ Mark complete
      </button>
    );
  }
  return (
    <>
      <button
        onClick={() => setShowSummary(true)}
        title="This profile is marked 100% complete — click for the summary"
        className="px-2 py-0.5 rounded text-xs font-semibold border border-fvp-ok/60 bg-fvp-ok/15 text-fvp-ok hover:bg-fvp-ok/25 cursor-pointer"
      >
        ✓ Complete
      </button>
      {showSummary && <CompletionSummary onClose={() => setShowSummary(false)} />}
    </>
  );
}

function CompletionSummary({ onClose }: { onClose: () => void }) {
  // Narrow selectors: a bare useAppStore() re-rendered on every playback tick.
  const currentFile = useAppStore((st) => st.currentFile);
  const movieTitle = useAppStore((st) => st.movieTitle);
  const movieYear = useAppStore((st) => st.movieYear);
  const duration = useAppStore((st) => st.duration);
  const snips = useAppStore((st) => st.snips);
  const completedAt = useAppStore((st) => st.completedAt);
  const authorHandle = useAppStore((st) => st.authorHandle);
  const flagCount = useAppStore((st) => st.flags.length);
  const markerCount = useAppStore((st) => st.markers.length);
  const lastSavedPath = useAppStore((st) => st.lastSavedPath);
  const s = { currentFile, movieTitle, movieYear, duration, snips, completedAt, authorHandle, lastSavedPath };
  const inc = useAppStore((st) => st.incrementOpenModalCount);
  const dec = useAppStore((st) => st.decrementOpenModalCount);
  useEffect(() => {
    inc();
    return () => dec();
  }, [inc, dec]);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [onClose]);

  const fileName = s.currentFile?.split(/[\\/]/).pop() ?? "";
  const title = s.movieTitle ? `${s.movieTitle}${s.movieYear ? ` (${s.movieYear})` : ""}` : fileName;
  const runtimeMs = Math.round(s.duration * 1000);

  const byAction = new Map<string, { n: number; ms: number }>();
  const byCategory = new Map<string, number>();
  for (const sn of s.snips) {
    const a = byAction.get(sn.action.type) ?? { n: 0, ms: 0 };
    a.n += 1;
    a.ms += sn.end_ms - sn.start_ms;
    byAction.set(sn.action.type, a);
    for (const c of sn.categories) byCategory.set(c, (byCategory.get(c) ?? 0) + 1);
  }
  const skipped = byAction.get("skip")?.ms ?? 0;
  const completed = s.completedAt ? new Date(s.completedAt * 1000).toLocaleString() : "";

  const unmark = () => {
    useAppStore.setState({ completedAt: null });
    useAppStore.getState().showToast("Profile marked as not complete.", "info", 2500);
    onClose();
  };

  return (
    <div className="fixed inset-0 z-[60] bg-black/60 flex items-center justify-center" onClick={onClose}>
      <div
        className="bg-fvp-surface border border-fvp-border rounded-lg shadow-2xl w-[460px] max-h-[80vh] flex flex-col text-xs"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="px-5 pt-4 pb-3 border-b border-fvp-border">
          <div className="text-fvp-ok font-semibold text-[11px] uppercase tracking-wider">✓ Profile complete</div>
          <div className="text-sm font-semibold text-fvp-text mt-0.5">{title}</div>
          <div className="text-fvp-muted mt-0.5">
            Completed {completed}
            {s.authorHandle ? ` · by ${s.authorHandle}` : ""}
          </div>
        </div>

        <div className="px-5 py-3 overflow-y-auto space-y-3">
          <div className="grid grid-cols-3 gap-2 text-center">
            <Stat label="Snips" value={String(s.snips.length)} />
            <Stat label="Time skipped" value={clock(skipped)} />
            <Stat
              label="Of runtime"
              value={runtimeMs > 0 ? `${((skipped / runtimeMs) * 100).toFixed(1)}%` : "—"}
            />
          </div>

          <Section title="By action">
            {[...byAction.entries()]
              .sort((a, b) => b[1].n - a[1].n)
              .map(([type, v]) => (
                <Row key={type} left={ACTION_LABEL[type] ?? type} right={`${v.n} · ${clock(v.ms)}`} />
              ))}
          </Section>

          <Section title="By category">
            {[...byCategory.entries()]
              .sort((a, b) => b[1] - a[1])
              .map(([cat, n]) => (
                <Row
                  key={cat}
                  left={
                    <span className="flex items-center gap-1.5">
                      <span className="w-2 h-2 rounded-sm" style={{ background: CATEGORY_COLOR[cat] ?? "#79c0ff" }} />
                      {cat}
                    </span>
                  }
                  right={String(n)}
                />
              ))}
          </Section>

          <Section title="Also">
            <Row left="Flags" right={String(flagCount)} />
            <Row left="Markers" right={String(markerCount)} />
            {s.lastSavedPath && <Row left="Saved to" right={s.lastSavedPath.split(/[\\/]/).pop() ?? ""} />}
          </Section>
        </div>

        <div className="px-5 py-3 border-t border-fvp-border flex items-center justify-between">
          <button
            onClick={unmark}
            className="px-2 py-1 rounded text-fvp-muted hover:text-fvp-warn hover:bg-fvp-surface2"
            title="Remove the 'complete' status (e.g. to keep editing). Save afterwards to update the file."
          >
            Mark as not complete
          </button>
          <button onClick={onClose} className="px-3 py-1.5 bg-fvp-accent hover:opacity-90 text-white rounded">
            Close
          </button>
        </div>
      </div>
    </div>
  );
}

function Stat({ label, value }: { label: string; value: string }) {
  return (
    <div className="bg-fvp-bg border border-fvp-border rounded px-2 py-1.5">
      <div className="text-sm font-semibold text-fvp-text tabular-nums">{value}</div>
      <div className="text-[10px] text-fvp-muted">{label}</div>
    </div>
  );
}

function Section({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <div>
      <div className="text-[10px] uppercase tracking-wider text-fvp-muted mb-1">{title}</div>
      <div className="space-y-0.5">{children}</div>
    </div>
  );
}

function Row({ left, right }: { left: React.ReactNode; right: string }) {
  return (
    <div className="flex justify-between gap-3 text-fvp-text">
      <span className="min-w-0 truncate">{left}</span>
      <span className="text-fvp-muted tabular-nums shrink-0">{right}</span>
    </div>
  );
}
