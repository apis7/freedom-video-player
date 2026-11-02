import { invoke } from "@tauri-apps/api/core";
import { useAppStore } from "../state/appStore";
import { libraryIpc } from "../ipc/library";
import { tmdbIpc } from "../ipc/tmdb";
import type { SubtitleEntry } from "../ipc/subtitles";

// ── Types (mirror src-tauri/src/commands/parents_guide.rs) ──────────────

export interface PgItem {
  text: string;
  spoiler: boolean;
}
export interface PgCategory {
  id: "nudity" | "violence" | "profanity" | "alcohol" | "frightening" | string;
  name: string;
  severity: string | null;
  severity_votes: number;
  total_votes: number;
  expected_items: number;
  items: PgItem[];
}
export interface ParentsGuide {
  imdb_id: string;
  title: string;
  url: string;
  fetched_at: number;
  categories: PgCategory[];
}

/** In-flight network fetches, so two requests for the same title share
 *  one (the log showed duplicate simultaneous fetches). */
const inflight = new Map<string, Promise<ParentsGuide>>();

export function fetchParentsGuide(
  imdbId: string,
  opts: { force?: boolean; cacheOnly?: boolean } = {},
): Promise<ParentsGuide> {
  const call = () =>
    invoke<ParentsGuide>("parents_guide_fetch", {
      imdbId,
      force: opts.force ?? false,
      cacheOnly: opts.cacheOnly ?? false,
    });
  if (opts.cacheOnly) return call();
  const existing = inflight.get(imdbId);
  if (existing) return existing;
  const p = call().finally(() => inflight.delete(imdbId));
  inflight.set(imdbId, p);
  return p;
}

// ── Which movie? ────────────────────────────────────────────────────────

const TT_RE = /\btt\d{7,10}\b/;

/**
 * Best guess at this movie's IMDb id, via TMDb. Prefers the library's own
 * TMDb match for the open file; falls back to a TMDb title+year search.
 */
export async function guessImdbId(
  currentFile: string | null,
  title: string | null,
  year: number | null,
): Promise<string | null> {
  let tmdbId: number | null = null;
  if (currentFile) {
    try {
      const rows = await libraryIpc.listItems();
      tmdbId = rows.find((r) => r.file.path === currentFile)?.identity.tmdb_id ?? null;
    } catch {
      /* library off / unavailable */
    }
  }
  if (tmdbId == null && title) {
    const results = await tmdbIpc.search(title);
    const norm = (s: string) => s.toLowerCase().replace(/[^a-z0-9]/g, "");
    const best =
      results.find((r) => norm(r.title) === norm(title) && (year == null || r.release_year === year)) ??
      results.find((r) => year != null && r.release_year === year) ??
      results[0];
    tmdbId = best?.tmdb_id ?? null;
  }
  if (tmdbId == null) return null;
  const d = await tmdbIpc.details(tmdbId);
  return d.imdb_id && /^tt\d+$/.test(d.imdb_id) ? d.imdb_id : null;
}

/** IMDb id for the Creator's current movie: saved IMDb link → saved
 *  imdbId metadata → TMDb guess. */
export async function resolveImdbIdForCurrent(): Promise<string | null> {
  const s = useAppStore.getState();
  const fromUrl = s.imdbUrl?.match(TT_RE)?.[0];
  if (fromUrl) return fromUrl;
  if (s.imdbId && TT_RE.test(s.imdbId)) return s.imdbId.match(TT_RE)![0];
  const title =
    s.movieTitle ??
    (s.currentFile ? (s.currentFile.split(/[\\/]/).pop() ?? "").replace(/\.[^.]+$/, "") : null);
  return guessImdbId(s.currentFile, title, s.movieYear);
}

// ── Checklist persistence ───────────────────────────────────────────────

const checkKey = (tt: string) => `fvp.pg.checked.${tt}`;
export function itemKey(catId: string, text: string): string {
  let h = 0;
  for (let i = 0; i < text.length; i++) h = (h * 31 + text.charCodeAt(i)) | 0;
  return `${catId}:${(h >>> 0).toString(36)}`;
}
export function loadChecked(tt: string): Set<string> {
  try {
    return new Set(JSON.parse(localStorage.getItem(checkKey(tt)) || "[]"));
  } catch {
    return new Set();
  }
}
export function saveChecked(tt: string, s: Set<string>) {
  try {
    localStorage.setItem(checkKey(tt), JSON.stringify([...s]));
  } catch {}
}

// ── Severity → AutoSnip word-list categories ────────────────────────────

const WORDLIST_TO_PG: Record<string, string> = {
  language: "profanity",
  "language-mild": "profanity",
  blasphemy: "profanity",
  sex: "nudity",
  "sex-references": "nudity",
  violence: "violence",
  alcohol: "alcohol",
  "drug-references": "alcohol",
};

/** IMDb's winning severity for an AutoSnip category, if the guide covers it. */
export function severityForWordlistCategory(g: ParentsGuide, wordlistCat: string): string | null {
  const pgId = WORDLIST_TO_PG[wordlistCat];
  if (!pgId) return null;
  return g.categories.find((c) => c.id === pgId)?.severity ?? null;
}

// ── Profanity cross-check ───────────────────────────────────────────────

interface WordFamily {
  key: string;
  label: string;
  /** How the guide refers to it ("f-word", "f***", "fuck"…). */
  mention: RegExp;
  /** How it shows up in subtitles (incl. censored forms). */
  inSubs: RegExp;
}

const FAMILIES: WordFamily[] = [
  { key: "f", label: "F-word", mention: /\bf[-\s]?words?\b|\bf[-\s]?bombs?\b|\bf\*+k|\bfuck|\bfrick/i,
    inSubs: /\b(?:mother)?f+u+c+k\w*|\bf[*#@!-]{2,}k?\w*|\bmotherf\w*/gi },
  { key: "s", label: "S-word", mention: /\bs[-\s]?words?\b|\bsh\*+t|\bshit/i,
    inSubs: /\b(?:bull)?shit\w*|\bsh[*#@!-]{1,}t\w*/gi },
  { key: "gd", label: "God's name in vain (G-D, OMG)", mention: /god\s*-?\s*damn|goddam|\bg-?d\b|god'?s name|lord'?s name|\bomg\b|oh my god/i,
    inSubs: /\bgod\s*-?\s*damn\w*|\bgoddam\w*|\boh,?\s+my\s+god\b/gi },
  { key: "jc", label: "Jesus / Christ (exclamation)", mention: /\bjesus\b|\bchrist\b/i,
    inSubs: /\bjesus\b|\bchrist\b/gi },
  { key: "damn", label: "damn", mention: /\bdamn|\bdammit/i, inSubs: /\bdamn\w*|\bdammit\b/gi },
  { key: "hell", label: "hell", mention: /\bhell\b/i, inSubs: /\bhell\b/gi },
  { key: "ass", label: "ass", mention: /\bass(?:hole)?s?\b|\ba-?word\b|jackass|dumbass/i,
    inSubs: /\b(?:jack|dumb|smart|bad)?ass(?:hole)?s?\b/gi },
  { key: "bitch", label: "b-word", mention: /\bb-?words?\b|\bbitch/i, inSubs: /\bbitch\w*/gi },
  { key: "bastard", label: "bastard", mention: /\bbastard/i, inSubs: /\bbastard\w*/gi },
  { key: "crap", label: "crap", mention: /\bcrap/i, inSubs: /\bcrap\w*/gi },
  { key: "piss", label: "piss", mention: /\bpiss/i, inSubs: /\bpiss\w*/gi },
  { key: "dick", label: "d-word", mention: /\bdick\b|\bd-?word\b/i, inSubs: /\bdick(?:head)?s?\b/gi },
  { key: "c", label: "C-word", mention: /\bc-?word\b|\bcunt/i, inSubs: /\bcunt\w*/gi },
  { key: "n", label: "N-word / slurs", mention: /\bn-?word\b|racial slur|slurs?\b/i, inSubs: /\bnigg\w*/gi },
];

const NUM_WORDS: Record<string, number> = {
  one: 1, once: 1, single: 1, two: 2, twice: 2, couple: 2, three: 3, four: 4, five: 5,
  six: 6, seven: 7, eight: 8, nine: 9, ten: 10, eleven: 11, twelve: 12, dozen: 12,
  thirteen: 13, fourteen: 14, fifteen: 15, sixteen: 16, seventeen: 17, eighteen: 18,
  nineteen: 19, twenty: 20, thirty: 30, forty: 40, fifty: 50, hundred: 100,
};

/** First count within 6 words of the mention in the same sentence. */
function countNear(sentence: string, mention: RegExp): number | null {
  const m = mention.exec(sentence);
  if (!m) return null;
  const words = sentence.toLowerCase().split(/\s+/);
  // Locate the word index of the mention.
  const before = sentence.slice(0, m.index).trim();
  const at = before ? before.split(/\s+/).length : 0;
  let best: { d: number; n: number } | null = null;
  for (let i = Math.max(0, at - 6); i < Math.min(words.length, at + 7); i++) {
    if (/\d[:.]\d/.test(words[i]!)) continue; // times / decimals, not counts
    // "45 minute mark", "2 hours", "10 seconds", "30%", "13 years old"
    if (/^(?:-?min|minutes?|mins?|mark|secs?|seconds?|hours?|hrs?|h|m|s|percent|%|years?|yrs?)\b/.test(words[i + 1] ?? ""))
      continue;
    if (/(?:min|mins|minute|minutes|sec|secs|h|m|s|%)$/.test(words[i]!.replace(/[^a-z0-9%]/g, "")) && /\d/.test(words[i]!) && /[a-z%]$/.test(words[i]!))
      continue; // "45min", "90s", "30%"
    const w = words[i]!.replace(/[^a-z0-9+~]/g, "");
    const digits = w.match(/^~?(\d{1,4})\+?$/);
    const n = digits ? parseInt(digits[1]!, 10) : NUM_WORDS[w];
    if (n == null) continue;
    // "Rated 13" / years etc. — ignore implausible numbers.
    if (n > 500) continue;
    const d = Math.abs(i - at);
    if (!best || d < best.d) best = { d, n };
  }
  return best?.n ?? null;
}

export interface CrossCheckRow {
  key: string;
  label: string;
  /** What IMDb said: a number, or null when only mentioned without a count. */
  imdbCount: number | null;
  /** The guide sentence(s) mentioning it. */
  imdbText: string;
  /** Subtitle lines containing it. */
  subsHits: { ms: number; text: string }[];
}

export function profanityCrossCheck(g: ParentsGuide, subs: SubtitleEntry[]): CrossCheckRow[] {
  const prof = g.categories.find((c) => c.id === "profanity");
  if (!prof) return [];
  const sentences = prof.items.flatMap((it) =>
    it.text.split(/(?<=[.!?;])\s+|\s+-\s+/).map((s) => s.trim()).filter(Boolean),
  );
  const rows: CrossCheckRow[] = [];
  for (const f of FAMILIES) {
    const hits = sentences.filter((s) => f.mention.test(s));
    if (hits.length === 0) continue;
    let count: number | null = null;
    for (const s of hits) {
      const n = countNear(s, new RegExp(f.mention.source, "i"));
      if (n != null) count = (count ?? 0) + n;
    }
    const subsHits: { ms: number; text: string }[] = [];
    for (const e of subs) {
      const found = e.text.match(new RegExp(f.inSubs.source, "gi"));
      if (found) for (let k = 0; k < found.length; k++) subsHits.push({ ms: e.start_ms, text: e.text });
    }
    rows.push({ key: f.key, label: f.label, imdbCount: count, imdbText: hits.join(" … "), subsHits });
  }
  return rows;
}

// ── Quoted dialogue + timestamps → review markers ───────────────────────

export interface MarkerSuggestion {
  ms: number;
  /** Why: the guide item text. */
  reason: string;
  kind: "quote" | "time";
  catId: string;
}

const norm = (s: string) =>
  s.toLowerCase().replace(/[’']/g, "").replace(/[^a-z0-9]+/g, " ").trim();

/** Quoted lines in guide items ("…") located in the subtitles. */
export function findQuotedLines(g: ParentsGuide, subs: SubtitleEntry[]): MarkerSuggestion[] {
  if (subs.length === 0) return [];
  // Two-entry windows so quotes spanning a subtitle break still match.
  const windows = subs.map((e, i) => ({
    ms: e.start_ms,
    text: norm(e.text + " " + (subs[i + 1]?.text ?? "")),
  }));
  const out: MarkerSuggestion[] = [];
  for (const c of g.categories) {
    for (const it of c.items) {
      const quotes = [...it.text.matchAll(/["“”]([^"“”]{6,200})["“”]/g)].map((m) => m[1]!);
      for (const q of quotes) {
        const nq = norm(q);
        if (nq.split(" ").length < 2) continue;
        // Long quotes: match on the first 6 words (paraphrase-tolerant).
        const probe = nq.split(" ").slice(0, 6).join(" ");
        for (const w of windows) {
          if (w.text.includes(probe)) {
            out.push({ ms: w.ms, reason: it.text, kind: "quote", catId: c.id });
          }
        }
      }
    }
  }
  return dedupe(out);
}

/** Explicit times in guide items: "1:02:30", "at 45:10", "45 minute mark",
 *  "1h 15m". Only times within the movie's duration are kept. */
export function findTimestamps(g: ParentsGuide, durationSec: number): MarkerSuggestion[] {
  const maxMs = durationSec > 0 ? durationSec * 1000 : Infinity;
  const out: MarkerSuggestion[] = [];
  for (const c of g.categories) {
    for (const it of c.items) {
      const t = it.text;
      const add = (ms: number) => {
        if (ms > 0 && ms <= maxMs) out.push({ ms, reason: it.text, kind: "time", catId: c.id });
      };
      for (const m of t.matchAll(/\b(\d{1,2}):([0-5]\d):([0-5]\d)\b/g))
        add((+m[1]! * 3600 + +m[2]! * 60 + +m[3]!) * 1000);
      // m:ss / mm:ss (not part of an h:mm:ss we already took)
      for (const m of t.matchAll(/(?<![\d:])(\d{1,3}):([0-5]\d)(?![\d:])/g))
        add((+m[1]! * 60 + +m[2]!) * 1000);
      for (const m of t.matchAll(/\b(\d{1,3})(?:\s*|-)(?:min(?:ute)?s?)\s*(?:mark|in|into)\b/gi))
        add(+m[1]! * 60_000);
      for (const m of t.matchAll(/\b(\d)\s*h(?:ours?|rs?)?\s*(\d{1,2})\s*m(?:in(?:ute)?s?)?\b/gi))
        add((+m[1]! * 60 + +m[2]!) * 60_000);
    }
  }
  return dedupe(out);
}

function dedupe(list: MarkerSuggestion[]): MarkerSuggestion[] {
  const seen = new Set<string>();
  return list
    .filter((s) => {
      const k = `${Math.round(s.ms / 2000)}|${s.reason}`;
      if (seen.has(k)) return false;
      seen.add(k);
      return true;
    })
    .sort((a, b) => a.ms - b.ms);
}

export function markerName(s: { reason: string }): string {
  const r = s.reason.replace(/\s+/g, " ").trim();
  return `IMDb: ${r.length > 50 ? r.slice(0, 49) + "…" : r}`;
}

// ── Custom AutoSnip terms (added from guide items) ──────────────────────

export interface CustomTerm {
  term: string;
  /** Guide category it came from ("nudity", …) and its display name. */
  catId: string;
  catName: string;
  /** The guide item text it was taken from (for context). */
  source: string;
}

const termsKey = (tt: string) => `fvp.pg.terms.${tt}`;
const PATH_TO_TT_KEY = "fvp.pg.pathToTt";

export function loadCustomTerms(tt: string): CustomTerm[] {
  try {
    const v = JSON.parse(localStorage.getItem(termsKey(tt)) || "[]");
    return Array.isArray(v) ? v : [];
  } catch {
    return [];
  }
}
export function saveCustomTerms(tt: string, terms: CustomTerm[]) {
  try {
    localStorage.setItem(termsKey(tt), JSON.stringify(terms));
  } catch {}
}

/** Remember which IMDb title a video file is, so AutoSnip can find the
 *  file's custom terms without a network lookup. */
export function rememberPathTitle(path: string, tt: string) {
  try {
    const m = JSON.parse(localStorage.getItem(PATH_TO_TT_KEY) || "{}");
    m[path] = tt;
    localStorage.setItem(PATH_TO_TT_KEY, JSON.stringify(m));
  } catch {}
}
export function customTermsForFile(path: string): CustomTerm[] {
  try {
    const tt = JSON.parse(localStorage.getItem(PATH_TO_TT_KEY) || "{}")[path];
    return tt ? loadCustomTerms(tt) : [];
  } catch {
    return [];
  }
}

/** Same rule as the backend matcher: single words match whole tokens
 *  only ("ass" never matches "class"); phrases match as substrings. */
export function termMatches(textLower: string, term: string): boolean {
  const kw = term.toLowerCase().trim();
  if (!kw) return false;
  if (/\s/.test(kw)) return textLower.includes(kw.replace(/\*+$/, ""));
  const words = textLower.split(/[^\p{L}\p{N}']+/u);
  // Trailing * = word-beginning match: "convuls*" → convulsing, convulsed…
  if (kw.endsWith("*")) {
    const stem = kw.replace(/\*+$/, "");
    return stem.length > 0 && words.some((w) => w.startsWith(stem));
  }
  return words.some((w) => w === kw);
}

export function subtitleHits(subs: SubtitleEntry[], term: string): SubtitleEntry[] {
  return subs.filter((e) => termMatches(e.text.toLowerCase(), term));
}

const COMMON_WORDS = new Set(
  ("a about after all also an and any are as at back be because been but by can come could day do " +
    "even first for from get give go good have he her him his how i if in into is it its just know " +
    "like look make man me more most my new no not now of on one only or other our out over people " +
    "say see she so some take than that the their them then there these they thing think this time " +
    "to two up us use want way we well what when which who will with work would year you your yes " +
    "yeah oh hey okay ok come got going gonna right here where why little big old said says").split(" "),
);

/** Why a term might be too broad (null = looks fine). */
export function breadthWarning(term: string, hits: number): string | null {
  const t = term.trim().toLowerCase();
  if (!t) return null;
  const core = t.replace(/[^\p{L}\p{N}]/gu, "");
  if (!/\s/.test(t) && COMMON_WORDS.has(t.replace(/\*+$/, ""))) return "very common word — will flag lots of innocent lines";
  if (t.endsWith("*") && core.length < 5) return "short word-start with * — will match many unrelated words";
  if (core.length < 4) return "very short — likely to match unrelated lines";
  if (hits > 15) return `matches ${hits} subtitle lines — probably too broad`;
  return null;
}

/** AutoSnip matches for a file's custom terms against loaded subtitles. */
export function customTermMatches(
  path: string,
  subs: SubtitleEntry[],
): import("../ipc/autosnip").AutoSnipMatch[] {
  const terms = customTermsForFile(path);
  const out: import("../ipc/autosnip").AutoSnipMatch[] = [];
  subs.forEach((e, idx) => {
    const lower = e.text.toLowerCase();
    for (const t of terms) {
      if (!termMatches(lower, t.term)) continue;
      out.push({
        category: `IMDb guide: ${t.catName}`,
        bucket: "flag",
        keyword: t.term,
        subtitle_index: idx,
        start_ms: e.start_ms,
        end_ms: e.end_ms,
        text: e.text,
      });
    }
  });
  return out;
}
