import { useEffect, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { useAppStore } from "../../state/appStore";
import { useHubStore } from "../../state/hubStore";
import { hubIpc, asHubError, type HubProfileDetail, type LibraryCandidate } from "../../ipc/hub";
import { applyDownloadedProfile } from "../../utils/openFileFlow";
import { hasUnsavedWork, confirmDiscardUnsaved } from "../../utils/unsavedWork";
import { sanitizeForDisplay } from "../../utils/sanitize";
import { HubModal, btnPrimary, btnSecondary } from "./HubModal";
import { HubSignInForm } from "./HubSignInForm";

const VIDEO_EXTENSIONS = ["mkv", "mp4", "avi", "mov", "m4v", "webm", "wmv", "flv", "mpg", "mpeg", "ts", "m2ts"];

/**
 * "Open in FVP" (`fvp://profile/<id>` from the website): look the profile up,
 * find the film in the Library (IMDb id first, then title + year), confirm,
 * download beside the video, and open it with the profile on.
 */
export function OpenFromHubDialog({ id }: { id: number }) {
  const close = useHubStore((s) => s.closeAll);
  const account = useHubStore((s) => s.account);
  const refreshAccount = useHubStore((s) => s.refreshAccount);
  const [profile, setProfile] = useState<HubProfileDetail | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [candidates, setCandidates] = useState<LibraryCandidate[] | null>(null);
  const [video, setVideo] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    void refreshAccount();
  }, [refreshAccount]);

  useEffect(() => {
    let cancelled = false;
    setProfile(null);
    setLoadError(null);
    setCandidates(null);
    setVideo(null);
    void (async () => {
      try {
        const p = await hubIpc.profile(id);
        if (cancelled) return;
        setProfile(p);
        try {
          const c = await hubIpc.libraryCandidates(p.movie.imdb_id, p.movie.title, p.movie.year);
          if (cancelled) return;
          setCandidates(c);
          // One clear match: pre-select it. Several (or none): the user picks.
          if (c.length === 1) setVideo(c[0]!.path);
        } catch {
          if (!cancelled) setCandidates([]);
        }
      } catch (e) {
        if (!cancelled) setLoadError(asHubError(e).message);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [id]);

  const chooseFile = async () => {
    const picked = await open({
      multiple: false,
      filters: [
        { name: "Video", extensions: VIDEO_EXTENSIONS },
        { name: "All files", extensions: ["*"] },
      ],
    });
    if (typeof picked === "string" && picked.length > 0) {
      if (picked.toLowerCase().endsWith(".free")) {
        setError("That’s a profile file. Please choose the video.");
        return;
      }
      setError(null);
      setVideo(picked);
    }
  };

  const go = async () => {
    if (!profile || !video || busy) return;
    const current = useAppStore.getState().currentFile;
    if (current !== video && hasUnsavedWork()) {
      if (!(await confirmDiscardUnsaved("Opening another file"))) return;
    }
    setBusy(true);
    setError(null);
    let path: string;
    try {
      path = await hubIpc.download(profile.id, video, profile.name);
    } catch (e) {
      const err = asHubError(e);
      if (err.code === "unauthorized" || err.code === "not_signed_in") await refreshAccount();
      setError(err.message);
      setBusy(false);
      return;
    }
    // Apply first; close only once it worked, so a failure shows here
    // instead of vanishing with the dialog.
    try {
      await applyDownloadedProfile(video, path);
    } catch (e) {
      const name = path.split(/[\\/]/).pop() ?? path;
      setError(`Downloaded as ${name}, but opening it failed: ${e instanceof Error ? e.message : String(e)}`);
      setBusy(false);
      return;
    }
    close();
    const name = path.split(/[\\/]/).pop() ?? path;
    useAppStore.getState().showToast(`Downloaded “${profile.name}” as ${name}. It’s turned on.`, "info", 7000);
  };

  const film = profile ? `${profile.movie.title}${profile.movie.year ? ` (${profile.movie.year})` : ""}` : "";

  return (
    <HubModal title="Open in FVP" onClose={() => !busy && close()}>
      {loadError ? (
        <>
          <p className="text-xs text-fvp-err mb-4" role="alert">
            {loadError}
          </p>
          <div className="flex justify-end">
            <button className={btnSecondary} onClick={close}>
              Close
            </button>
          </div>
        </>
      ) : !profile ? (
        <p className="text-xs text-fvp-muted py-4 text-center">Looking up the profile on the FVP Hub…</p>
      ) : (
        <>
          <p className="text-sm text-fvp-text mb-1">
            Download “{sanitizeForDisplay(profile.name)}” for {sanitizeForDisplay(film)}?
          </p>
          <p className="text-[11px] text-fvp-muted mb-3">
            by {sanitizeForDisplay(profile.uploader)} · v{profile.version} · {profile.snip_count} snip
            {profile.snip_count === 1 ? "" : "s"}. It’s saved next to the video, which then opens with the profile on.
          </p>

          <div className="mb-3">
            <div className="text-[11px] uppercase tracking-wider text-fvp-muted mb-1">Video file</div>
            {candidates === null ? (
              <p className="text-xs text-fvp-muted">Looking for the film in your Library…</p>
            ) : (
              <div className="flex flex-col gap-1">
                {candidates.length === 0 && !video && (
                  <p className="text-xs text-fvp-muted">This film isn’t in your Library. Choose the video file.</p>
                )}
                {candidates.length > 1 && (
                  <p className="text-xs text-fvp-muted">Several files in your Library could be this film. Pick one:</p>
                )}
                {candidates.length > 1 &&
                  candidates.map((c) => (
                    <label key={c.path} className="flex items-start gap-2 text-xs cursor-pointer">
                      <input
                        type="radio"
                        name="hub-video"
                        checked={video === c.path}
                        onChange={() => setVideo(c.path)}
                        className="mt-0.5 accent-fvp-accent"
                      />
                      <span className="font-mono text-[11px] text-fvp-text break-all">{c.path}</span>
                    </label>
                  ))}
                {video && !(candidates.length > 1 && candidates.some((c) => c.path === video)) && (
                  <div className="font-mono text-[11px] text-fvp-text break-all">{video}</div>
                )}
                <div>
                  <button className="text-[11px] text-fvp-accent hover:underline" onClick={() => void chooseFile()}>
                    {video ? "Choose another video file…" : "Choose the video file…"}
                  </button>
                </div>
              </div>
            )}
          </div>

          {account && !account.signed_in && (
            <div className="mb-3 p-3 rounded border border-fvp-accent/50 bg-fvp-accent/10">
              <HubSignInForm intro="Downloading needs a free FVP Hub account. Sign in to continue." />
            </div>
          )}

          {error && (
            <p className="mb-3 text-[11px] text-fvp-err" role="alert">
              {error}
            </p>
          )}

          <div className="flex justify-end gap-2">
            <button className={btnSecondary} onClick={close} disabled={busy}>
              Cancel
            </button>
            <button className={btnPrimary} onClick={() => void go()} disabled={busy || !video || !account?.signed_in}>
              {busy ? "Downloading…" : "Download & open"}
            </button>
          </div>
        </>
      )}
    </HubModal>
  );
}
