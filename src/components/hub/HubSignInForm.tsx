import { useState } from "react";
import { hubIpc, asHubError } from "../../ipc/hub";
import { useHubStore } from "../../state/hubStore";
import { openFvpSite, FVP_SITE_HOST } from "../../siteConfig";
import { btnPrimary, inputCls } from "./HubModal";

/**
 * Username + password sign-in to the FVP Hub. Used in Settings and inline
 * in the Hub dialogs when an action needs an account. The password goes
 * straight to the Rust side (which talks to the Hub) and is never stored.
 */
export function HubSignInForm({
  onSignedIn,
  intro,
}: {
  onSignedIn?: (username: string) => void;
  intro?: string;
}) {
  const setAccount = useHubStore((s) => s.setAccount);
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const submit = async () => {
    if (busy) return;
    if (!username.trim() || !password) {
      setError("Enter your FVP Hub username and password.");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const acct = await hubIpc.signIn(username, password);
      setPassword("");
      setAccount(acct);
      onSignedIn?.(acct.username ?? username.trim());
    } catch (e) {
      setError(asHubError(e).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <form
      className="flex flex-col gap-2"
      onSubmit={(e) => {
        e.preventDefault();
        void submit();
      }}
    >
      {intro && <p className="text-[11px] text-fvp-muted">{intro}</p>}
      <div className="flex flex-wrap gap-2">
        <input
          value={username}
          onChange={(e) => setUsername(e.target.value)}
          placeholder="Username"
          autoComplete="username"
          spellCheck={false}
          maxLength={64}
          className={`${inputCls} flex-1 min-w-[140px]`}
          aria-label="FVP Hub username"
        />
        <input
          type="password"
          value={password}
          onChange={(e) => setPassword(e.target.value)}
          placeholder="Password"
          autoComplete="current-password"
          maxLength={128}
          className={`${inputCls} flex-1 min-w-[140px]`}
          aria-label="FVP Hub password"
        />
        <button type="submit" disabled={busy} className={btnPrimary}>
          {busy ? "Signing in…" : "Sign in"}
        </button>
      </div>
      {error && (
        <p className="text-[11px] text-fvp-err" role="alert">
          {error}
        </p>
      )}
      <p className="text-[11px] text-fvp-muted">
        No account?{" "}
        <button type="button" className="text-fvp-accent hover:underline" onClick={() => void openFvpSite("/signup")}>
          Create one on {FVP_SITE_HOST}
        </button>{" "}
        (free).
      </p>
    </form>
  );
}
