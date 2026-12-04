// Tiny client for the Hub API (/api, proxied by nginx to the fvp-hub container).
// Used by /signup, /login and /account. No framework.

export interface Me {
  username: string;
  email: string | null;
  has_email: boolean;
  created_at: string;
}

export class HubError extends Error {
  constructor(
    public code: string,
    message: string,
    public status: number,
  ) {
    super(message);
  }
}

const FALLBACK: Record<number, string> = {
  0: "Couldn’t reach the server. Check your connection and try again.",
  429: "Too many attempts. Please wait a few minutes and try again.",
  502: "The account service isn’t available right now. Please try again in a few minutes.",
  503: "The account service isn’t available right now. Please try again in a few minutes.",
};

/** GET when `body` is undefined, otherwise POST JSON. Throws HubError on any failure. */
export async function api<T>(path: string, body?: unknown): Promise<T> {
  const init: RequestInit =
    body === undefined
      ? { method: "GET", credentials: "same-origin" }
      : {
          method: "POST",
          credentials: "same-origin",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(body),
        };
  let res: Response;
  try {
    res = await fetch(path, init);
  } catch {
    throw new HubError("network", FALLBACK[0], 0);
  }
  let data: any = null;
  try {
    data = await res.json();
  } catch {
    /* non-JSON body */
  }
  if (!res.ok) {
    const message =
      (data && typeof data.message === "string" && data.message) ||
      FALLBACK[res.status] ||
      "Something went wrong. Please try again.";
    throw new HubError((data && data.error) || `http_${res.status}`, message, res.status);
  }
  return data as T;
}

/** The signed-in user, or null when signed out. Other failures throw. */
export async function getMe(): Promise<Me | null> {
  try {
    return await api<Me>("/api/account/me");
  } catch (e) {
    if (e instanceof HubError && e.status === 401) return null;
    throw e;
  }
}

/** Show a message in a status element (role="alert" / aria-live on the element). */
export function say(el: HTMLElement | null, text: string, kind: "error" | "ok" | "info" = "error") {
  if (!el) return;
  el.textContent = text;
  el.dataset.kind = kind;
  el.hidden = text === "";
}

/**
 * Mark one field invalid (or clear all with `null`), and focus it.
 *
 * The form's status box (role="alert") sits at the top of the form and may be
 * off-screen by the time the field is focused, so the same message is also
 * shown right under the field (aria-hidden: the alert has already announced it).
 * With no field, the status box itself is scrolled into view.
 */
export function markInvalid(form: HTMLFormElement, field: HTMLElement | null) {
  form.querySelectorAll("[aria-invalid]").forEach((el) => el.removeAttribute("aria-invalid"));
  form.querySelectorAll(".field-error").forEach((el) => el.remove());
  const status = form.querySelector<HTMLElement>(".status[role='alert']");
  const message = status && !status.hidden && status.dataset.kind === "error" ? status.textContent ?? "" : "";
  if (field) {
    field.setAttribute("aria-invalid", "true");
    if (message) {
      const note = document.createElement("p");
      note.className = "field-error";
      note.setAttribute("aria-hidden", "true");
      note.textContent = message;
      const box = field.closest(".field");
      if (box) box.append(note);
      else field.insertAdjacentElement("afterend", note);
    }
    field.focus({ preventScroll: true });
    field.closest(".field")?.scrollIntoView({ block: "nearest" });
  } else if (message && status) {
    status.scrollIntoView({ block: "nearest" });
  }
}

/**
 * Wire every `button[data-toggle-password="<input id>"]` to show/hide its password field.
 * The button's visible word lives in a `[data-label]` child ("Show" / "Hide"); a
 * visually-hidden " password" after it completes the accessible name.
 */
export function wirePasswordToggles(root: ParentNode = document) {
  root.querySelectorAll<HTMLButtonElement>("button[data-toggle-password]").forEach((btn) => {
    const input = document.getElementById(btn.dataset.togglePassword!) as HTMLInputElement | null;
    const label = btn.querySelector<HTMLElement>("[data-label]") ?? btn;
    if (!input) return;
    btn.hidden = false;
    btn.addEventListener("click", () => {
      const show = input.type === "password";
      input.type = show ? "text" : "password";
      label.textContent = show ? "Hide" : "Show";
    });
  });
}

/** Put every password field back to hidden (e.g. after a successful submit). */
export function hidePasswords(root: ParentNode = document) {
  root.querySelectorAll<HTMLButtonElement>("button[data-toggle-password]").forEach((btn) => {
    const input = document.getElementById(btn.dataset.togglePassword!) as HTMLInputElement | null;
    if (input && input.type === "text") btn.click();
  });
}

/** Disable a form's controls while a request runs. */
export function busy(form: HTMLFormElement, on: boolean) {
  form.querySelectorAll<HTMLButtonElement | HTMLInputElement>("button, input").forEach((el) => {
    if (el.closest("altcha-widget")) return; // the widget manages its own controls
    if (on === (el.dataset.wasDisabled !== undefined)) return; // already in that state
    if (on) {
      el.dataset.wasDisabled = String(el.disabled);
      el.disabled = true;
    } else {
      el.disabled = el.dataset.wasDisabled === "true";
      delete el.dataset.wasDisabled;
    }
  });
  form.setAttribute("aria-busy", String(on));
}

/** Client-side copies of the hub's rules, for instant feedback. The hub re-checks everything. */
export const RULES = {
  usernameMin: 3,
  usernameMax: 32,
  passwordMin: 10,
  passwordMax: 128,
  reserved: ["admin", "administrator", "root", "fvp", "hub", "support", "moderator", "system", "anonymous", "null"],
};

export function usernameProblem(u: string): string | null {
  if (u.length < RULES.usernameMin || u.length > RULES.usernameMax)
    return `Usernames are ${RULES.usernameMin} to ${RULES.usernameMax} characters long.`;
  if (!/^[A-Za-z0-9_.-]+$/.test(u)) return "Usernames can only use letters A–Z, digits, and the characters _ . -";
  if (!/^[A-Za-z0-9]/.test(u)) return "Usernames must start with a letter or a digit.";
  if (RULES.reserved.includes(u.toLowerCase())) return "That username is reserved. Please pick another.";
  return null;
}

export function passwordProblem(pw: string, username: string): string | null {
  const len = [...pw].length;
  if (len < RULES.passwordMin) return `Passwords must be at least ${RULES.passwordMin} characters long.`;
  if (len > RULES.passwordMax) return `Passwords can be at most ${RULES.passwordMax} characters long.`;
  if (username && pw.toLowerCase() === username.toLowerCase())
    return "Your password can’t be the same as your username.";
  return null;
}

/** Loose check only (the hub has the real rule): something@something.something, no spaces. */
export function emailProblem(e: string): string | null {
  return /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(e) ? null : "That doesn’t look like an email address.";
}
