// Tiny client for the Hub API (/api, proxied by nginx to the fvp-hub container).
// Used by the account pages, the Hub pages and the header. No framework.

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
    /** The full JSON error body (e.g. `profile_id` on a duplicate upload). */
    public data: Record<string, unknown> = {},
  ) {
    super(message);
  }
}

const FALLBACK: Record<number, string> = {
  0: "Couldn’t reach the server. Check your connection and try again.",
  429: "Too many attempts. Please wait a few minutes and try again.",
  502: "The FVP Hub isn’t available right now. Please try again in a few minutes.",
  503: "The FVP Hub isn’t available right now. Please try again in a few minutes.",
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
    throw new HubError((data && data.error) || `http_${res.status}`, message, res.status, data && typeof data === "object" ? data : {});
  }
  return data as T;
}

/** The signed-in user, or null when signed out. Other failures throw. */
export async function getMe(): Promise<Me | null> {
  try {
    // Always 200 ({ me: null } when signed out), so pages don't log a 401.
    return (await api<{ me: Me | null }>("/api/account/session")).me;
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
 * A field's error is shown once, right under the field (in its own role="alert"),
 * instead of in the form's status box at the top. With no field, the status box
 * keeps the message and is scrolled into view.
 */
export function markInvalid(form: HTMLFormElement, field: HTMLElement | null) {
  form.querySelectorAll("[aria-invalid]").forEach((el) => el.removeAttribute("aria-invalid"));
  form.querySelectorAll(".field-error").forEach((el) => el.remove());
  const status = form.querySelector<HTMLElement>(".status[role='alert']");
  const message = status && !status.hidden && status.dataset.kind === "error" ? status.textContent ?? "" : "";
  if (field) {
    field.setAttribute("aria-invalid", "true");
    if (message && status) {
      // Shown once only: the top alert is cleared and the message moves under
      // the field, in its own alert so screen readers still announce it.
      status.textContent = "";
      status.hidden = true;
      const note = document.createElement("p");
      note.className = "field-error";
      note.setAttribute("role", "alert");
      const box = field.closest(".field");
      if (box) box.append(note);
      else field.insertAdjacentElement("afterend", note);
      // Fill it after it is in the page, so the alert is reliably announced.
      requestAnimationFrame(() => (note.textContent = message));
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

// ---------------------------------------------------------------------------
// Signed-in state shared by the header and the pages (one request per page).

let mePromise: Promise<Me | null> | null = null;

/** `getMe()`, fetched once per page load and shared. */
export function sharedMe(): Promise<Me | null> {
  if (!mePromise) mePromise = getMe();
  return mePromise;
}

/** Tell the header (and anyone else) that the signed-in state changed. */
export function announceMe(me: Me | null) {
  mePromise = Promise.resolve(me);
  window.dispatchEvent(new CustomEvent<Me | null>("fvp:me", { detail: me }));
}

/**
 * A `?next=` value that is safe to send the user to after sign-in: a path on
 * this site only ("/hub/upload", "/hub/profile?id=3"). Anything else → null.
 */
export function safeNext(raw: string | null | undefined): string | null {
  if (!raw) return null;
  if (!raw.startsWith("/") || raw.startsWith("//") || raw.startsWith("/\\")) return null;
  if (/[\u0000-\u001f\\]/.test(raw)) return null;
  try {
    const u = new URL(raw, location.origin);
    if (u.origin !== location.origin) return null;
    return u.pathname + u.search + u.hash;
  } catch {
    return null;
  }
}

/** The `next` query parameter of this page, made safe. */
export function nextParam(): string | null {
  return safeNext(new URLSearchParams(location.search).get("next"));
}

/** "/login?next=<current page>" */
export function loginHref(next: string = location.pathname + location.search): string {
  return `/login?next=${encodeURIComponent(next)}`;
}

// ---------------------------------------------------------------------------
// Hub data and rendering. All user-supplied text goes in via textContent.

export interface Category {
  name: string;
  count: number;
  ms: number;
}
export interface MovieRef {
  id: number;
  title: string;
  year: number | null;
  imdb_id: string | null;
}
/** The video file a profile was made from (never its name or size). */
export interface SourceDetails {
  width?: number;
  height?: number;
  duration_ms?: number;
  bitrate_bps?: number;
  container?: string;
  video_codec?: string;
  audio_codecs?: string[];
  fps?: number;
}
export interface ProfileCard {
  id: number;
  name: string;
  version: number;
  /** The author's pseudonym (not the account's username). */
  uploader: string;
  /** When the author marked it finished, if they did. */
  finished_at: string | null;
  source: SourceDetails | null;
  snip_count: number;
  total_cut_ms: number;
  total_affected_ms: number;
  duration_ms: number;
  categories: Category[];
  maps_filtered: string | null;
  maps_unfiltered: string | null;
  has_agenda_notice: boolean;
  signed: boolean;
  downloads: number;
  created_at: string;
  movie: MovieRef;
}
export interface Maps {
  tier: string;
  summary: string;
}
export interface ProfileDetail extends Omit<ProfileCard, "maps_filtered" | "maps_unfiltered"> {
  maps_filtered: Maps | null;
  maps_unfiltered: Maps | null;
  agenda_notice: { text: string; author: string | null } | null;
  signer_pubkey: string | null;
  versions: { id: number; version: number; created_at: string }[];
  latest_id: number;
  /** True when the signed-in account uploaded it. */
  uploaded_by_you: boolean;
}
export interface MovieSummary {
  id: number;
  imdb_id: string | null;
  title: string;
  year: number | null;
  profile_count: number;
}

type Child = Node | string | null | undefined | false;

/** Tiny element builder. Strings become text nodes (never HTML). */
export function h<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  attrs: Record<string, string | number | boolean | undefined> = {},
  ...children: Child[]
): HTMLElementTagNameMap[K] {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v === undefined || v === false) continue;
    if (k === "class") el.className = String(v);
    else el.setAttribute(k, v === true ? "" : String(v));
  }
  for (const c of children) {
    if (c === null || c === undefined || c === false) continue;
    el.append(c);
  }
  return el;
}

/** 0 → "0 s", 45 000 → "45 s", 252 000 → "4 min 12 s", 7 380 000 → "2 h 03 min". */
export function fmtDuration(ms: number): string {
  const s = Math.round(ms / 1000);
  if (s < 60) return `${s} s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m} min${s % 60 ? ` ${s % 60} s` : ""}`;
  return `${Math.floor(m / 60)} h ${String(m % 60).padStart(2, "0")} min`;
}

export function fmtDate(iso: string): string {
  const d = new Date(iso);
  return isNaN(d.getTime()) ? "" : d.toLocaleDateString(undefined, { year: "numeric", month: "short", day: "numeric" });
}

export function plural(n: number, one: string, many = `${one}s`): string {
  return `${n.toLocaleString()} ${n === 1 ? one : many}`;
}

export const TIER_LABEL: Record<string, string> = {
  family: "Family",
  teen: "Teen",
  adult: "Adult",
  married_adult: "Married Adult",
  degrading: "Degrading",
};

export function movieLabel(m: { title: string; year: number | null }): string {
  return m.year ? `${m.title} (${m.year})` : m.title;
}

export function tierChip(tier: string | null, which: "filtered" | "unfiltered"): HTMLElement | null {
  if (!tier) return null;
  const label = TIER_LABEL[tier] ?? tier;
  return h(
    "span",
    { class: `tier tier--${tier}`, title: which === "filtered" ? "MAPS tier with this profile" : "MAPS tier of the movie as released" },
    h("span", { class: "tier-k" }, which === "filtered" ? "With profile" : "As released"),
    label,
  );
}

export function categoryChips(cats: Category[], max = 6): HTMLElement {
  const list = h("ul", { class: "chips", "aria-label": "Categories" });
  for (const c of cats.slice(0, max)) {
    list.append(h("li", { class: "chip", title: `${plural(c.count, "snip")}, ${fmtDuration(c.ms)}` }, c.name));
  }
  if (cats.length > max) list.append(h("li", { class: "chip chip--more" }, `+${cats.length - max} more`));
  return list;
}

/** One profile as a card (movie page, Hub home, account page). */
export function profileCard(p: ProfileCard, opts: { showMovie?: boolean } = {}): HTMLElement {
  const badges = h("p", { class: "badges" });
  if (p.version > 1) badges.append(h("span", { class: "badge" }, `v${p.version}`));
  if (p.signed) badges.append(h("span", { class: "badge badge--signed", title: "Signed by its author; the Hub checked the signature at upload" }, "Signed"));
  if (p.has_agenda_notice) badges.append(h("span", { class: "badge badge--agenda", title: "Includes an Agenda Notice" }, "Agenda Notice"));
  const tiers = h("p", { class: "tiers" });
  for (const t of [tierChip(p.maps_filtered, "filtered"), tierChip(p.maps_unfiltered, "unfiltered")]) if (t) tiers.append(t);

  return h(
    "article",
    { class: "pcard" },
    opts.showMovie ? h("p", { class: "pcard-movie" }, h("a", { href: `/hub/movie?id=${p.movie.id}` }, movieLabel(p.movie))) : null,
    h("h3", { class: "pcard-name" }, h("a", { href: `/hub/profile?id=${p.id}` }, p.name)),
    h(
      "p",
      { class: "pcard-by" },
      "by ",
      h("strong", {}, p.uploader),
      p.finished_at ? ` · finished ${fmtDate(p.finished_at)}` : ` · ${fmtDate(p.created_at)}`,
    ),
    badges.childNodes.length ? badges : null,
    h(
      "dl",
      { class: "pcard-stats" },
      h("div", {}, h("dt", {}, "Snips"), h("dd", {}, p.snip_count.toLocaleString())),
      h("div", {}, h("dt", {}, "Cut"), h("dd", {}, fmtDuration(p.total_cut_ms))),
      h("div", {}, h("dt", {}, "Downloads"), h("dd", {}, p.downloads.toLocaleString())),
    ),
    p.categories.length ? categoryChips(p.categories) : null,
    tiers.childNodes.length ? tiers : null,
  );
}

/** Replace a container's contents. */
export function fill(el: HTMLElement, ...children: Child[]) {
  el.replaceChildren();
  for (const c of children) if (c) el.append(c);
}

/** Point the page's canonical link at the current URL (pages that take ?id=). */
export function setCanonical(pathAndQuery: string) {
  const link = document.querySelector<HTMLLinkElement>("link[rel='canonical']");
  if (link) link.href = new URL(pathAndQuery, link.href).href;
}

/** The page's `?id=` as a positive integer string (the Hub's public ids), or null. */
export function parseIdParam(): string | null {
  const v = new URLSearchParams(location.search).get("id") ?? "";
  return /^[1-9][0-9]{0,17}$/.test(v) ? v : null;
}

/** One movie (a search hit) as a card, in the same family as the profile cards. */
export function movieCard(m: MovieSummary): HTMLElement {
  return h(
    "article",
    { class: "pcard mcard" },
    h("p", { class: "pcard-movie" }, m.year ? `Movie · ${m.year}` : "Movie"),
    h("h3", { class: "pcard-name" }, h("a", { href: `/hub/movie?id=${m.id}` }, m.title)),
    m.imdb_id ? h("p", { class: "pcard-by" }, `IMDb ${m.imdb_id}`) : null,
    h(
      "dl",
      { class: "pcard-stats" },
      h("div", {}, h("dt", {}, "Profiles"), h("dd", {}, m.profile_count.toLocaleString())),
    ),
    h("p", { class: "mcard-go" }, h("a", { class: "link-arrow", href: `/hub/movie?id=${m.id}`, "aria-hidden": "true", tabindex: "-1" }, "See its profiles")),
  );
}

/**
 * The "nothing here yet" block: an empty film strip (no snips on it), a heading,
 * one line, and the upload action. `uploadHref` is /hub/upload, or the sign-in
 * page with ?next= when signed out.
 */
export function emptyShelf(opts: { heading: string; line: string; uploadHref: string; headingLevel?: "h2" | "h3" }): HTMLElement {
  const strip = h("div", { class: "empty-strip", "aria-hidden": "true" });
  for (let i = 0; i < 10; i++) strip.append(h("span", { class: "empty-cell" }));
  strip.append(h("span", { class: "empty-head" }));
  return h(
    "div",
    { class: "shelf-empty" },
    strip,
    h(opts.headingLevel ?? "h3", { class: "shelf-empty-h" }, opts.heading),
    h("p", {}, opts.line),
    h("a", { class: "btn", href: opts.uploadHref }, "Upload one of yours"),
  );
}
