import { useEffect, useState } from "react";
import { useAppStore } from "../../state/appStore";
import { useHubStore } from "../../state/hubStore";
import { hubIpc, asHubError, hubProfilePath } from "../../ipc/hub";
import { openFvpSite } from "../../siteConfig";
import { buildFreeFileForUpload, uploadBlocker } from "../../utils/exportProfile";
import { HubModal, btnPrimary, btnSecondary } from "./HubModal";
import { HubSignInForm } from "./HubSignInForm";

/**
 * Creator → "Upload to FVP Hub…": confirm, then post the profile (built
 * exactly like Save). Needs a sign-in; the app solves the Hub's
 * anti-robot puzzle itself, which takes a moment.
 */
export function UploadToHubModal() {
  const close = useHubStore((s) => s.closeAll);
  const account = useHubStore((s) => s.account);
  const refreshAccount = useHubStore((s) => s.refreshAccount);
  const movieTitle = useAppStore((s) => s.movieTitle);
  const movieYear = useAppStore((s) => s.movieYear);
  const imdbId = useAppStore((s) => s.imdbId);
  const imdbUrl = useAppStore((s) => s.imdbUrl);
  const snipCount = useAppStore((s) => s.snips.length);
  const profileAuthor = useAppStore((s) => s.profileAuthor);
  const authorHandle = useAppStore((s) => s.authorHandle);
  const author = (profileAuthor ?? authorHandle ?? "").trim();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [duplicateId, setDuplicateId] = useState<number | null>(null);

  useEffect(() => {
    void refreshAccount();
  }, [refreshAccount]);

  const blocker = uploadBlocker();
  const imdbShown = imdbId ?? (imdbUrl ? /tt\d{7,9}/i.exec(imdbUrl)?.[0] ?? null : null);

  const upload = async () => {
    if (busy) return;
    setBusy(true);
    setError(null);
    setDuplicateId(null);
    try {
      const built = await buildFreeFileForUpload();
      if (!built.ok) {
        setError(built.error);
        return;
      }
      const r = await hubIpc.upload(built.file);
      close();
      useAppStore.getState().showToast(
        r.version > 1 ? `Uploaded to the FVP Hub as version ${r.version}.` : "Uploaded to the FVP Hub.",
        "info",
        12_000,
        { label: "View on the Hub", onClick: () => void openFvpSite(hubProfilePath(r.id)) },
      );
    } catch (e) {
      const err = asHubError(e);
      if (err.code === "unauthorized" || err.code === "not_signed_in") {
        await refreshAccount();
      }
      if (err.code === "duplicate" && err.profile_id) setDuplicateId(err.profile_id);
      setError(err.message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <HubModal title="Upload to FVP Hub" onClose={() => !busy && close()}>
      {blocker ? (
        <>
          <p className="text-xs text-fvp-warn mb-4" role="alert">
            {blocker}
          </p>
          <div className="flex justify-end">
            <button className={btnSecondary} onClick={close}>
              OK
            </button>
          </div>
        </>
      ) : (
        <>
          <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-xs mb-3">
            <dt className="text-fvp-muted">Movie</dt>
            <dd className="text-fvp-text">
              {movieTitle}
              {movieYear ? ` (${movieYear})` : ""}
            </dd>
            <dt className="text-fvp-muted">IMDb</dt>
            <dd className="text-fvp-text">{imdbShown ?? <span className="text-fvp-muted">not set</span>}</dd>
            <dt className="text-fvp-muted">Author</dt>
            <dd className="text-fvp-text">
              {author || (
                <span className="text-fvp-muted">
                  none set: shown under your FVP Hub username{account?.username ? ` (${account.username})` : ""}
                </span>
              )}
            </dd>
            <dt className="text-fvp-muted">Snips</dt>
            <dd className="text-fvp-text">{snipCount}</dd>
          </dl>
          <p className="text-[11px] text-fvp-muted mb-3">
            The title, year, IMDb id and author come from Movie info. A pseudonym belongs to the first account that
            uploads with it. The Hub removes your video’s file name and size before
            storing the profile.{" "}
            <strong className="text-fvp-text">
              Uploads are public. They may later be offered through a paid site — see{" "}
              <button className="text-fvp-accent hover:underline" onClick={() => void openFvpSite("/terms")}>
                Terms
              </button>
              .
            </strong>
          </p>

          {account && !account.signed_in && (
            <div className="mb-3 p-3 rounded border border-fvp-accent/50 bg-fvp-accent/10">
              <HubSignInForm intro="Uploading needs a free FVP Hub account. Sign in to continue." />
            </div>
          )}

          {error && (
            <div className="mb-3 text-[11px] text-fvp-err" role="alert">
              {error}
              {duplicateId !== null && (
                <>
                  {" "}
                  <button className="text-fvp-accent hover:underline" onClick={() => void openFvpSite(hubProfilePath(duplicateId))}>
                    View it on the Hub
                  </button>
                </>
              )}
            </div>
          )}

          <div className="flex items-center justify-between gap-2">
            <span className="text-[11px] text-fvp-muted">
              {account?.signed_in ? `Signed in as ${account.username}` : ""}
              {busy ? " · Uploading (FVP is solving the Hub’s anti-robot check first)…" : ""}
            </span>
            <div className="flex gap-2">
              <button className={btnSecondary} onClick={close} disabled={busy}>
                Cancel
              </button>
              <button className={btnPrimary} onClick={() => void upload()} disabled={busy || !account?.signed_in}>
                {busy ? "Uploading…" : "Upload"}
              </button>
            </div>
          </div>
        </>
      )}
    </HubModal>
  );
}
