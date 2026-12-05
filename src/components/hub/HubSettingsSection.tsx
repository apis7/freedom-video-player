import { useEffect, useState } from "react";
import { hubIpc, asHubError } from "../../ipc/hub";
import { useHubStore } from "../../state/hubStore";
import { openFvpSite, FVP_SITE_HOST } from "../../siteConfig";
import { HubSignInForm } from "./HubSignInForm";
import { btnSecondary } from "./HubModal";

/** Settings → FVP Hub: sign in / signed in as X / sign out. */
export function HubSettingsSection() {
  const account = useHubStore((s) => s.account);
  const refresh = useHubStore((s) => s.refreshAccount);
  const setAccount = useHubStore((s) => s.setAccount);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState<string | null>(null);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const signOut = async () => {
    setBusy(true);
    setNote(null);
    try {
      await hubIpc.signOut();
      setAccount({ signed_in: false, username: null });
      setNote("Signed out.");
    } catch (e) {
      setNote(asHubError(e).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex flex-col gap-3">
      <p className="text-[11px] text-fvp-muted">
        The FVP Hub on{" "}
        <button className="text-fvp-accent hover:underline" onClick={() => void openFvpSite("/hub")}>
          {FVP_SITE_HOST}
        </button>{" "}
        is where people share profiles. Signed in, you can download profiles for the video you’re watching
        and upload yours from the Profile Creator. Finding profiles needs no account.
      </p>
      {account === null ? (
        <div className="text-xs text-fvp-muted">Checking…</div>
      ) : account.signed_in ? (
        <div className="flex flex-wrap items-center gap-3 p-2 rounded border border-fvp-border bg-fvp-surface text-xs">
          <span>
            Signed in as <strong className="text-fvp-text">{account.username}</strong>
          </span>
          <button onClick={() => void signOut()} disabled={busy} className={btnSecondary}>
            {busy ? "Signing out…" : "Sign out"}
          </button>
          <button className="text-fvp-accent hover:underline text-[11px]" onClick={() => void openFvpSite("/account")}>
            Your account on the website
          </button>
        </div>
      ) : (
        <HubSignInForm onSignedIn={() => setNote(null)} />
      )}
      {note && <div className="text-[11px] text-fvp-muted">{note}</div>}
      <p className="text-[11px] text-fvp-muted">
        Your sign-in is kept in Windows Credential Manager and lasts 180 days from its last use. You can also
        sign this computer out from your account page on the website.
      </p>
    </div>
  );
}
