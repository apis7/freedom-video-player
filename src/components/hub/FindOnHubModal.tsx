import { useCallback, useEffect, useRef, useState } from "react";
import clsx from "clsx";
import { useAppStore } from "../../state/appStore";
import { useHubStore } from "../../state/hubStore";
import { profileIpc } from "../../ipc";
import { hubIpc, asHubError, hubProfilePath, MAPS_TIER_LABEL, currentSourceDetails, type HubMatch } from "../../ipc/hub";
import type { SourceDetails } from "../../ipc/types";
import { openFvpSite } from "../../siteConfig";
import { applyDownloadedProfile } from "../../utils/openFileFlow";
import { sanitizeForDisplay } from "../../utils/sanitize";
import { HubModal, btnPrimary, btnSecondary } from "./HubModal";
import { HubSignInForm } from "./HubSignInForm";

function fmtLen(ms: number): string {
  const s = Math.round(ms / 1000);
  if (s < 60) return `${s} s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m} min${s % 60 ? ` ${s % 60} s` : ""}`;
  return `${Math.floor(m / 60)} h ${String(m % 60).padStart(2, "0")} min`;
}

function fmtClock(ms: number): string {
  const t = Math.round(ms / 1000);
  return `${Math.floor(t / 3600)}:${String(Math.floor((t % 3600) / 60)).padStart(2, "0")}:${String(t % 60).padStart(2, "0")}`;
}

/** "Made from" facts for a Hub profile, each flagged when it differs from
 *  the open file (`mine`). */
function sourceFacts(src: SourceDetails, mine: SourceDetails | null): { text: string; differs: string | null }[] {
  const out: { text: string; differs: string | null }[] = [];
  const same = (a?: string | null, b?: string | null) => !a || !b || a.toLowerCase() === b.toLowerCase();
  if (src.width && src.height) {
    const d = mine?.width && mine.height && (mine.width !== src.width || mine.height !== src.height);
    out.push({ text: `${src.width}×${src.height}`, differs: d ? `yours is ${mine!.width}×${mine!.height}` : null });
  }
  if (src.duration_ms) {
    const delta = mine?.duration_ms ? Math.abs(mine.duration_ms - src.duration_ms) / 1000 : 0;
    out.push({
      text: fmtClock(src.duration_ms),
      differs: delta >= 0.5 ? `length differs by ${delta < 10 ? delta.toFixed(1) : Math.round(delta)} s` : null,
    });
  }
  if (src.bitrate_bps) out.push({ text: `${(src.bitrate_bps / 1_000_000).toFixed(1)} Mb/s`, differs: null });
  if (src.container) {
    out.push({ text: src.container, differs: same(src.container, mine?.container) ? null : `yours is ${mine!.container}` });
  }
  if (src.video_codec) {
    out.push({ text: src.video_codec, differs: same(src.video_codec, mine?.video_codec) ? null : `yours is ${mine!.video_codec}` });
  }
  if (src.audio_codecs?.length) out.push({ text: `audio ${src.audio_codecs.join(", ")}`, differs: null });
  if (src.fps) {
    const d = mine?.fps && Math.abs(mine.fps - src.fps) > 0.01;
    out.push({ text: `${Math.round(src.fps * 1000) / 1000} fps`, differs: d ? `yours is ${Math.round(mine!.fps! * 1000) / 1000} fps` : null });
  }
  return out;
}

type Phase =
  | { kind: "fingerprint" }
  | { kind: "searching" }
  | { kind: "results"; matches: HubMatch[] }
  | { kind: "error"; message: string };

/**
 * "Find profiles on the FVP Hub" for the open video. Sends only the video's
 * fingerprint (length, format, picture hashes), shows the Hub's matches,
 * and "Download & use" saves the chosen one beside the video and turns it on.
 */
export function FindOnHubModal() {
  const close = useHubStore((s) => s.closeAll);
  const account = useHubStore((s) => s.account);
  const refreshAccount = useHubStore((s) => s.refreshAccount);
  const currentFile = useAppStore((s) => s.currentFile);
  const [phase, setPhase] = useState<Phase>({ kind: "fingerprint" });
  const [busyId, setBusyId] = useState<number | null>(null);
  const [rowError, setRowError] = useState<{ id: number; message: string } | null>(null);
  /** A download waiting for the user to sign in. */
  const [needSignIn, setNeedSignIn] = useState<{ match: HubMatch; reason: string } | null>(null);
  /** The open file's own details, to compare with each profile's source. */
  const [mine, setMine] = useState<SourceDetails | null>(null);
  // Only the newest search may write its result; nothing writes after unmount.
  const searchSeq = useRef(0);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    void currentSourceDetails()
      .then((r) => {
        if (cancelled) return;
        const f = useAppStore.getState().currentFile;
        const norm = (p: string) => p.replace(/\\/g, "/").toLowerCase();
        setMine(r && r.path && f && norm(r.path) === norm(f) ? r.source : null);
      })
      .catch(() => {
        if (!cancelled) setMine(null);
      });
    return () => {
      cancelled = true;
    };
  }, [currentFile]);

  useEffect(() => {
    if (account === null) void refreshAccount();
  }, [account, refreshAccount]);

  const search = useCallback(async () => {
    const file = useAppStore.getState().currentFile;
    if (!file) return;
    const seq = ++searchSeq.current;
    const live = () => mountedRef.current && seq === searchSeq.current;
    setPhase({ kind: "fingerprint" });
    try {
      // Normally already computed at file open; compute_cached otherwise.
      const fp = useAppStore.getState().currentFileFingerprint ?? (await profileIpc.computeFingerprint(file));
      if (!live()) return;
      setPhase({ kind: "searching" });
      const matches = await hubIpc.findMatches(fp);
      if (!live()) return;
      setPhase({ kind: "results", matches });
    } catch (e) {
      if (!live()) return;
      setPhase({ kind: "error", message: asHubError(e).message });
    }
  }, []);

  useEffect(() => {
    void search();
  }, [search, currentFile]);

  const download = async (m: HubMatch) => {
    const file = useAppStore.getState().currentFile;
    if (!file || busyId !== null) return;
    if (!useHubStore.getState().account?.signed_in) {
      setNeedSignIn({ match: m, reason: "Downloading needs a free FVP Hub account. Sign in to continue." });
      return;
    }
    setBusyId(m.id);
    setRowError(null);
    try {
      const path = await hubIpc.download(m.id, file, m.name);
      await applyDownloadedProfile(file, path);
      const name = path.split(/[\\/]/).pop() ?? path;
      useAppStore.getState().showToast(`Downloaded “${m.name}” as ${name}. It’s turned on.`, "info", 7000);
      setBusyId(null);
      close();
    } catch (e) {
      const err = asHubError(e);
      if (err.code === "unauthorized" || err.code === "not_signed_in") {
        await refreshAccount();
        if (!mountedRef.current) return;
        setNeedSignIn({ match: m, reason: err.message });
      } else if (mountedRef.current) {
        setRowError({ id: m.id, message: err.message });
      }
      if (mountedRef.current) setBusyId(null);
    }
  };

  // No backdrop / Esc close while a download is being applied.
  const safeClose = () => {
    if (busyId !== null) return;
    close();
  };

  return (
    <HubModal title="Find profiles on the FVP Hub" onClose={safeClose} width="w-[640px]">
      <p className="text-[11px] text-fvp-muted mb-3">
        FVP sent the Hub this video’s fingerprint (its length, format and a few picture fingerprints), not its
        name or location. <strong className="text-fvp-text">Exact</strong>: made for a copy like yours.{" "}
        <strong className="text-fvp-text">Close</strong>: probably the same film, check the snips before relying on it.
      </p>

      {needSignIn && (
        <div className="mb-3 p-3 rounded border border-fvp-accent/50 bg-fvp-accent/10">
          <HubSignInForm
            intro={needSignIn.reason}
            onSignedIn={() => {
              const m = needSignIn.match;
              setNeedSignIn(null);
              void download(m);
            }}
          />
        </div>
      )}

      <div className="flex-1 min-h-0 overflow-y-auto">
        {phase.kind === "fingerprint" && <p className="text-xs text-fvp-muted py-6 text-center">Reading the video’s fingerprint…</p>}
        {phase.kind === "searching" && <p className="text-xs text-fvp-muted py-6 text-center">Searching the FVP Hub…</p>}
        {phase.kind === "error" && (
          <div className="py-4 text-center">
            <p className="text-xs text-fvp-err mb-3" role="alert">
              {phase.message}
            </p>
            <button className={btnSecondary} onClick={() => void search()}>
              Try again
            </button>
          </div>
        )}
        {phase.kind === "results" && phase.matches.length === 0 && (
          <div className="py-6 text-center text-xs text-fvp-muted">
            No profiles on the FVP Hub match this video yet.
            <div className="mt-2">
              <button className="text-fvp-accent hover:underline" onClick={() => void openFvpSite("/hub")}>
                Search the Hub by title
              </button>{" "}
              (a profile for another copy of the film may need adjusting), or make one in the Profile Creator.
            </div>
          </div>
        )}
        {phase.kind === "results" && phase.matches.length > 0 && (
          <ul className="divide-y divide-fvp-border border-y border-fvp-border">
            {phase.matches.map((m) => (
              <li key={m.id} className="py-3 flex gap-3 items-start">
                <div className="flex-1 min-w-0">
                  <div className="flex items-center gap-2 flex-wrap">
                    <span className="text-sm font-medium text-fvp-text truncate">{sanitizeForDisplay(m.name)}</span>
                    <span
                      className={clsx(
                        "px-1.5 py-px text-[10px] rounded border font-medium uppercase tracking-wide",
                        m.quality === "exact"
                          ? "bg-fvp-ok/20 text-fvp-ok border-fvp-ok/40"
                          : "bg-fvp-accent/20 text-fvp-accent border-fvp-accent/40",
                      )}
                    >
                      {m.quality === "exact" ? "Exact" : "Close"}
                    </span>
                  </div>
                  <div className="mt-0.5 text-[11px] text-fvp-muted">
                    {sanitizeForDisplay(m.movie.title)}
                    {m.movie.year ? ` (${m.movie.year})` : ""} · by {sanitizeForDisplay(m.uploader)} · v{m.version}
                  </div>
                  <div className="mt-0.5 text-[11px] text-fvp-muted">
                    {m.snip_count} snip{m.snip_count === 1 ? "" : "s"} · skips {fmtLen(m.total_cut_ms)} ·{" "}
                    {m.downloads} download{m.downloads === 1 ? "" : "s"}
                    {m.maps_filtered ? ` · MAPS with profile: ${MAPS_TIER_LABEL[m.maps_filtered] ?? m.maps_filtered}` : ""}
                  </div>
                  {m.finished_at && (
                    <div className="mt-0.5 text-[11px] text-fvp-muted">
                      Finished {new Date(m.finished_at).toLocaleDateString(undefined, { year: "numeric", month: "short", day: "numeric" })}
                    </div>
                  )}
                  {m.source && sourceFacts(m.source, mine).length > 0 && (
                    <div className="mt-0.5 text-[11px] text-fvp-muted">
                      Made from:{" "}
                      {sourceFacts(m.source, mine).map((f, i) => (
                        <span key={i}>
                          {i > 0 ? " · " : ""}
                          <span className={f.differs ? "text-fvp-warn" : undefined} title={f.differs ?? undefined}>
                            {sanitizeForDisplay(f.text)}
                            {f.differs ? ` (${f.differs})` : ""}
                          </span>
                        </span>
                      ))}
                    </div>
                  )}
                  {m.categories.length > 0 && (
                    <div className="mt-1 flex flex-wrap gap-1">
                      {m.categories.slice(0, 6).map((c) => (
                        <span key={c.name} className="px-1.5 py-px text-[10px] rounded bg-fvp-surface2 text-fvp-muted">
                          {sanitizeForDisplay(c.name)} {c.count}
                        </span>
                      ))}
                      {m.categories.length > 6 && <span className="text-[10px] text-fvp-muted">+{m.categories.length - 6} more</span>}
                    </div>
                  )}
                  {rowError?.id === m.id && (
                    <p className="mt-1 text-[11px] text-fvp-err" role="alert">
                      {rowError.message}
                    </p>
                  )}
                </div>
                <div className="flex flex-col gap-1 items-stretch shrink-0">
                  <button className={btnPrimary} disabled={busyId !== null} onClick={() => void download(m)}>
                    {busyId === m.id ? "Downloading…" : "Download & use"}
                  </button>
                  <button className="text-[11px] text-fvp-accent hover:underline" onClick={() => void openFvpSite(hubProfilePath(m.id))}>
                    Details on the Hub
                  </button>
                </div>
              </li>
            ))}
          </ul>
        )}
      </div>

      <div className="mt-3 flex items-center justify-between text-[11px] text-fvp-muted">
        <span>
          {account?.signed_in ? (
            <>Signed in as {account.username}</>
          ) : (
            <>Downloading needs a free account.</>
          )}
        </span>
        <button className={btnSecondary} onClick={safeClose} disabled={busyId !== null}>
          Close
        </button>
      </div>
    </HubModal>
  );
}
