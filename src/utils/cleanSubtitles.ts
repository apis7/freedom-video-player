/**
 * Clean subtitles — find the words to hide in a subtitle track and mask them.
 *
 * Pure functions, no I/O. The rules are deliberately independent of any one
 * subtitle file, so a profile works with whatever subtitles the viewer has:
 *
 *   1. Word list — any listed word or phrase (profanity, sexual terms,
 *      blasphemy; see `clean_subtitle_terms` in the backend) is masked
 *      wherever it appears. Whole words only, case-insensitive.
 *   2. Muted audio — a word spoken while a Silence / Beep / Mute-dialogue /
 *      Audio-blur / Audio-replace snip is active is masked even if it isn't
 *      on the list. Subtitles don't carry per-word timing, so each word's
 *      time is estimated by spreading the line's duration across its words
 *      in proportion to their length.
 *   3. Allow — the profile author can review a masked word and let it
 *      through (e.g. a reverent "Thank God"). Stored in the profile as
 *      word + time and matched within ALLOW_TOLERANCE_MS, so it carries
 *      over to a different subtitle file with similar timing.
 *
 * Every masked word or phrase becomes MASK.
 */
import type { Snip, SubtitleAllow } from "../ipc/types";
import type { SubtitleEntry } from "../ipc/subtitles";

export const MASK = "*****";
export const ALLOW_TOLERANCE_MS = 3000;

/** Snip actions that take the sound away — words under them get masked. */
const MUTING_ACTIONS = new Set(["silence", "beep", "mute_dialogue", "audio_blur", "audio_replace"]);

export interface CleanTerm {
  term: string;
  category: string;
}

export interface SubtitleFlag {
  /** Stable key: entry index + character offset. */
  key: string;
  entryIndex: number;
  /** Character range in the entry's raw text. */
  start: number;
  end: number;
  /** The flagged word or phrase, lower-cased (what an Allow stores). */
  word: string;
  /** Estimated time the word is spoken, ms on the video timeline. */
  ms: number;
  reason: "word" | "muted";
  /** Word-list category ("language", "sex", "blasphemy", …) for reason "word". */
  category?: string;
  /** True when a matching Allow lets this one through. */
  allowed: boolean;
}

interface Token {
  text: string;
  lower: string;
  start: number;
  end: number;
}

/** Spans of markup that aren't spoken text: <i>…</i> tags and {\an8} ASS overrides. */
function markupRanges(text: string): Array<[number, number]> {
  const out: Array<[number, number]> = [];
  const re = /<[^>]*>|\{[^}]*\}/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(text))) out.push([m.index, m.index + m[0].length]);
  return out;
}

/** Words in a line, with their character positions, skipping markup. */
export function tokenize(text: string): Token[] {
  const skip = markupRanges(text);
  const inMarkup = (i: number) => skip.some(([a, b]) => i >= a && i < b);
  const out: Token[] = [];
  const re = /[\p{L}\p{N}]+(?:['’][\p{L}\p{N}]+)*/gu;
  let m: RegExpExecArray | null;
  while ((m = re.exec(text))) {
    if (inMarkup(m.index)) continue;
    out.push({
      text: m[0],
      lower: m[0].toLowerCase().replace(/’/g, "'"),
      start: m.index,
      end: m.index + m[0].length,
    });
  }
  return out;
}

/** Estimated spoken time (ms) of each token: the line's time span is shared
 *  out in proportion to word length. Returns [start, end] per token. */
function tokenTimes(tokens: Token[], startMs: number, endMs: number): Array<[number, number]> {
  const weights = tokens.map((t) => t.text.length + 1);
  const total = weights.reduce((a, b) => a + b, 0) || 1;
  const span = Math.max(0, endMs - startMs);
  let t = startMs;
  return weights.map((w) => {
    const a = t;
    t += (span * w) / total;
    return [a, t] as [number, number];
  });
}

/** Phrases split into words once, longest first so "god damn it" wins over "god". */
function compileTerms(terms: CleanTerm[]): Array<{ words: string[]; term: string; category: string }> {
  const seen = new Set<string>();
  const out: Array<{ words: string[]; term: string; category: string }> = [];
  for (const { term, category } of terms) {
    const words = tokenize(term).map((t) => t.lower);
    const key = words.join(" ");
    if (words.length === 0 || seen.has(key)) continue;
    seen.add(key);
    out.push({ words, term: key, category });
  }
  return out.sort((a, b) => b.words.length - a.words.length);
}

/**
 * Find every word to mask.
 * @param subDelayMs the viewer's subtitle delay: lines are shown that much
 *   later (or earlier, if negative), which is what lines up with snips.
 */
export function findFlags(
  entries: SubtitleEntry[],
  terms: CleanTerm[],
  snips: Snip[],
  allows: SubtitleAllow[],
  subDelayMs = 0,
): SubtitleFlag[] {
  const compiled = compileTerms(terms);
  const muting = snips
    .filter((s) => MUTING_ACTIONS.has(s.action.type) && s.end_ms > s.start_ms)
    .map((s) => [s.start_ms, s.end_ms] as [number, number]);
  const allowList = allows.map((a) => ({ ms: a.ms, word: a.word.toLowerCase() }));
  const isAllowed = (word: string, ms: number) =>
    allowList.some((a) => a.word === word && Math.abs(a.ms - ms) <= ALLOW_TOLERANCE_MS);

  const flags: SubtitleFlag[] = [];
  entries.forEach((e, entryIndex) => {
    const tokens = tokenize(e.text);
    if (tokens.length === 0) return;
    const start = e.start_ms + subDelayMs;
    const end = e.end_ms + subDelayMs;
    const times = tokenTimes(tokens, start, end);
    const covered = new Array<boolean>(tokens.length).fill(false);

    // 1. Word list (phrases first; a token is used by at most one match).
    for (let i = 0; i < tokens.length; i++) {
      if (covered[i]) continue;
      for (const c of compiled) {
        const n = c.words.length;
        if (i + n > tokens.length) continue;
        let ok = true;
        for (let k = 0; k < n; k++) {
          if (covered[i + k] || tokens[i + k]!.lower !== c.words[k]) {
            ok = false;
            break;
          }
        }
        if (!ok) continue;
        for (let k = 0; k < n; k++) covered[i + k] = true;
        const ms = Math.round((times[i]![0] + times[i + n - 1]![1]) / 2);
        flags.push({
          key: `${entryIndex}:${tokens[i]!.start}`,
          entryIndex,
          start: tokens[i]!.start,
          end: tokens[i + n - 1]!.end,
          word: c.term,
          ms,
          reason: "word",
          category: c.category,
          allowed: isAllowed(c.term, ms),
        });
        break;
      }
    }

    // 2. Words spoken under muted audio.
    if (muting.length > 0 && muting.some(([a, b]) => a < end && b > start)) {
      tokens.forEach((t, i) => {
        if (covered[i]) return;
        const mid = (times[i]![0] + times[i]![1]) / 2;
        if (!muting.some(([a, b]) => mid >= a - 150 && mid <= b + 150)) return;
        covered[i] = true;
        const ms = Math.round(mid);
        flags.push({
          key: `${entryIndex}:${t.start}`,
          entryIndex,
          start: t.start,
          end: t.end,
          word: t.lower,
          ms,
          reason: "muted",
          allowed: isAllowed(t.lower, ms),
        });
      });
    }
  });
  return flags.sort((a, b) => a.entryIndex - b.entryIndex || a.start - b.start);
}

/** The entries with every flagged, not-allowed word replaced by MASK. */
export function applyMasks(entries: SubtitleEntry[], flags: SubtitleFlag[]): SubtitleEntry[] {
  const byEntry = new Map<number, SubtitleFlag[]>();
  for (const f of flags) {
    if (f.allowed) continue;
    const list = byEntry.get(f.entryIndex) ?? [];
    list.push(f);
    byEntry.set(f.entryIndex, list);
  }
  return entries.map((e, i) => {
    const list = byEntry.get(i);
    if (!list) return e;
    let text = e.text;
    for (const f of [...list].sort((a, b) => b.start - a.start)) {
      text = text.slice(0, f.start) + MASK + text.slice(f.end);
    }
    return { ...e, text };
  });
}

/** Add or remove an Allow for a flag. Returns the new list. */
export function toggleAllow(allows: SubtitleAllow[], flag: SubtitleFlag): SubtitleAllow[] {
  const match = (a: SubtitleAllow) =>
    a.word.toLowerCase() === flag.word && Math.abs(a.ms - flag.ms) <= ALLOW_TOLERANCE_MS;
  return flag.allowed ? allows.filter((a) => !match(a)) : [...allows, { ms: flag.ms, word: flag.word }];
}
