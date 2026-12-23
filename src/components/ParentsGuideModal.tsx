import { useEffect, useMemo, useRef, useState } from "react";
import clsx from "clsx";
import { invoke } from "@tauri-apps/api/core";
import { useAppStore } from "../state/appStore";
import {
  fetchParentsGuide,
  findQuotedLines,
  findTimestamps,
  itemKey,
  loadChecked,
  markerName,
  profanityCrossCheck,
  resolveImdbIdForCurrent,
  saveChecked,
  loadCustomTerms,
  saveCustomTerms,
  rememberPathTitle,
  subtitleHits,
  breadthWarning,
  type CustomTerm,
  type MarkerSuggestion,
  type ParentsGuide,
} from "../utils/parentsGuide";
import type { SubtitleEntry } from "../ipc/subtitles";

const SEVERITY_STYLE: Record<string, string> = {
  None: "bg-fvp-ok/15 text-fvp-ok border-fvp-ok/40",
  Mild: "bg-fvp-accent/15 text-fvp-accent border-fvp-accent/40",
  Moderate: "bg-fvp-warn/15 text-fvp-warn border-fvp-warn/40",
  Severe: "bg-fvp-err/15 text-fvp-err border-fvp-err/40",
};

function fmt(ms: number): string {
  const s = Math.floor(ms / 1000);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = s % 60;
  return h > 0
    ? `${h}:${String(m).padStart(2, "0")}:${String(sec).padStart(2, "0")}`
    : `${m}:${String(sec).padStart(2, "0")}`;
}

type Load =
  | { state: "resolving" }
  | { state: "no-id" }
  | { state: "fetching"; tt: string }
  | { state: "error"; tt: string; error: string }
  | { state: "ready"; guide: ParentsGuide };

/**
 * IMDb Parents Guide for the movie in the Creator: severity summary,
 * profanity cross-check against the loaded subtitles, quoted-line and
 * timestamp markers, and a persistent tick-off checklist.
 */
export function ParentsGuideModal({ onClose }: { onClose: () => void }) {
  const inc = useAppStore((s) => s.incrementOpenModalCount);
  const dec = useAppStore((s) => s.decrementOpenModalCount);
  const subs = useAppStore((s) => s.subtitleEntries);
  const duration = useAppStore((s) => s.duration);
  const showToast = useAppStore((s) => s.showToast);
  const [load, setLoad] = useState<Load>({ state: "resolving" });
  const [checked, setChecked] = useState<Set<string>>(new Set());
  const [revealed, setRevealed] = useState<Set<string>>(new Set());
  const [terms, setTerms] = useState<CustomTerm[]>([]);
  const [addFor, setAddFor] = useState<{ catId: string; catName: string; text: string } | null>(null);
  const currentFile = useAppStore((s) => s.currentFile);

  useEffect(() => {
    inc();
    return () => dec();
  }, [inc, dec]);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      // Esc closes only the top-most dialog.
      if (addForOpen.current) setAddFor(null);
      else onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);
  const addForOpen = useRef(false);
  useEffect(() => {
    addForOpen.current = addFor !== null;
  }, [addFor]);

  const doFetch = async (tt: string, force: boolean) => {
    setLoad({ state: "fetching", tt });
    try {
      const guide = await fetchParentsGuide(tt, { force });
      setChecked(loadChecked(tt));
      setTerms(loadCustomTerms(tt));
      const f = useAppStore.getState().currentFile;
      if (f) rememberPathTitle(f, tt);
      setLoad({ state: "ready", guide });
    } catch (e) {
      setLoad({ state: "error", tt, error: String(e) });
    }
  };

  useEffect(() => {
    void (async () => {
      const tt = await resolveImdbIdForCurrent().catch(() => null);
      if (!tt) setLoad({ state: "no-id" });
      else void doFetch(tt, false);
    })();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const guide = load.state === "ready" ? load.guide : null;
  const cross = useMemo(() => (guide ? profanityCrossCheck(guide, subs) : []), [guide, subs]);
  const suggestions = useMemo<MarkerSuggestion[]>(
    () => (guide ? [...findQuotedLines(guide, subs), ...findTimestamps(guide, duration)].sort((a, b) => a.ms - b.ms) : []),
    [guide, subs, duration],
  );

  const addMarkers = (list: { ms: number; reason: string }[]) => {
    if (list.length === 0) return;
    const s = useAppStore.getState();
    s.commitToHistory();
    for (const m of list) s.addMarker(m.ms, markerName(m));
    showToast(`Added ${list.length} marker${list.length === 1 ? "" : "s"} — [ and ] jump between them.`, "info", 3500);
  };

  const toggleChecked = (k: string) => {
    if (!guide) return;
    setChecked((prev) => {
      const next = new Set(prev);
      if (next.has(k)) next.delete(k);
      else next.add(k);
      saveChecked(guide.imdb_id, next);
      return next;
    });
  };

  const updateTerms = (next: CustomTerm[]) => {
    if (!guide) return;
    setTerms(next);
    saveCustomTerms(guide.imdb_id, next);
    if (currentFile) rememberPathTitle(currentFile, guide.imdb_id);
  };

  const openImdb = () =>
    guide &&
    void invoke("open_external_url", { url: guide.url.split("?")[0] }).catch(() => {});

  return (
    <div className="fixed inset-0 bg-black/60 z-[55] flex items-center justify-center p-6" onClick={onClose}>
      <div
        role="dialog"
        aria-modal="true"
        className="bg-fvp-surface border border-fvp-border rounded-lg shadow-2xl flex flex-col max-w-[860px] w-full max-h-[85vh]"
        onClick={(e) => e.stopPropagation()}
      >
        <header className="px-5 pt-4 pb-3 border-b border-fvp-border shrink-0 flex items-start gap-3">
          <div className="flex-1 min-w-0">
            <div className="text-sm font-semibold text-fvp-text truncate">
              Parents guide{guide ? ` — ${guide.title}` : ""}
            </div>
            <div className="text-[11px] text-fvp-muted mt-0.5">
              {guide
                ? `From IMDb · fetched ${new Date(guide.fetched_at * 1000).toLocaleDateString()} · ${guide.imdb_id}`
                : "From IMDb's user-written parents guide"}
            </div>
          </div>
          {guide && (
            <>
              <button onClick={() => void doFetch(guide.imdb_id, true)} className="text-[11px] px-2 py-1 border border-fvp-border rounded text-fvp-text hover:bg-fvp-surface2">
                Refresh
              </button>
              <button onClick={openImdb} className="text-[11px] px-2 py-1 border border-fvp-border rounded text-fvp-text hover:bg-fvp-surface2">
                Open on IMDb ↗
              </button>
            </>
          )}
          <button onClick={onClose} className="text-fvp-muted hover:text-fvp-text text-lg leading-none px-1" aria-label="Close">
            ×
          </button>
        </header>

        <div className="overflow-y-auto px-5 py-3 flex-1 text-xs">
          {load.state === "resolving" && <div className="text-fvp-muted py-10 text-center">Finding this movie on TMDb…</div>}
          {load.state === "no-id" && (
            <div className="text-fvp-muted py-10 text-center">
              Couldn&apos;t work out which movie this is. Set the movie title (Movie Info) or add the IMDb link, then try again.
            </div>
          )}
          {load.state === "fetching" && <FetchingGuide tt={load.tt} />}
          {load.state === "error" && (
            <div className="py-8 text-center">
              <div className="text-fvp-err mb-3">{load.error}</div>
              <button onClick={() => void doFetch(load.tt, true)} className="px-3 py-1.5 bg-fvp-accent text-white rounded">
                Try again
              </button>
            </div>
          )}

          {guide && (
            <>
              {/* Severity summary */}
              <div className="flex flex-wrap gap-2 mb-4">
                {guide.categories.map((c) => (
                  <div
                    key={c.id}
                    className={clsx("px-2 py-1 rounded border text-[11px]", SEVERITY_STYLE[c.severity ?? ""] ?? "border-fvp-border text-fvp-muted")}
                    title={c.total_votes ? `${c.severity_votes} of ${c.total_votes} votes` : "No votes yet"}
                  >
                    <span className="font-semibold">{c.name}</span>: {c.severity ?? "—"}
                  </div>
                ))}
              </div>

              {/* Profanity cross-check */}
              <section className="mb-4">
                <div className="text-[10px] uppercase tracking-wider text-fvp-muted mb-1.5">Profanity cross-check</div>
                {subs.length === 0 ? (
                  <div className="text-fvp-muted">Load subtitles (Subs row / AutoSnip) to compare IMDb&apos;s counts with what&apos;s actually in the dialogue.</div>
                ) : cross.length === 0 ? (
                  <div className="text-fvp-muted">The guide doesn&apos;t name specific words.</div>
                ) : (
                  <table className="w-full text-[11px]">
                    <thead className="text-fvp-muted text-left">
                      <tr>
                        <th className="font-normal py-1">Word</th>
                        <th className="font-normal">IMDb says</th>
                        <th className="font-normal">In subtitles</th>
                        <th />
                      </tr>
                    </thead>
                    <tbody>
                      {cross.map((r) => {
                        const short = r.imdbCount != null && r.subsHits.length < r.imdbCount;
                        return (
                          <tr key={r.key} className="border-t border-fvp-border/50">
                            <td className="py-1 text-fvp-text">{r.label}</td>
                            <td title={r.imdbText} className="text-fvp-text cursor-help">
                              {r.imdbCount != null ? r.imdbCount : "mentioned"}
                            </td>
                            <td className={clsx(short ? "text-fvp-warn" : "text-fvp-text")}>
                              {r.subsHits.length}
                              {short && (
                                <span className="text-fvp-muted"> — {r.imdbCount! - r.subsHits.length} may be missing or censored in the subs</span>
                              )}
                            </td>
                            <td className="text-right">
                              {r.subsHits.length > 0 && (
                                <button
                                  onClick={() => addMarkers(r.subsHits.map((h) => ({ ms: h.ms, reason: `${r.label}: ${h.text}` })))}
                                  className="px-2 py-0.5 border border-fvp-border rounded hover:bg-fvp-surface2 text-fvp-text"
                                >
                                  Mark {r.subsHits.length}
                                </button>
                              )}
                            </td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                )}
              </section>

              {/* Located items */}
              <section className="mb-4">
                <div className="flex items-center justify-between mb-1.5">
                  <div className="text-[10px] uppercase tracking-wider text-fvp-muted">
                    Located on the timeline ({suggestions.length})
                  </div>
                  {suggestions.length > 0 && (
                    <button onClick={() => addMarkers(suggestions)} className="px-2 py-0.5 text-[11px] bg-fvp-accent text-white rounded">
                      Add all as markers
                    </button>
                  )}
                </div>
                {suggestions.length === 0 ? (
                  <div className="text-fvp-muted">
                    No guide item quotes a line found in the subtitles or gives a time.
                    {subs.length === 0 && " (Quotes can only be located once subtitles are loaded.)"}
                  </div>
                ) : (
                  <ul className="space-y-1">
                    {suggestions.map((s, i) => (
                      <li key={i} className="flex items-start gap-2">
                        <span className="font-mono text-fvp-muted w-14 shrink-0">{fmt(s.ms)}</span>
                        <span className="px-1 rounded text-[9px] border border-fvp-border text-fvp-muted shrink-0">
                          {s.kind === "quote" ? "quote" : "time"}
                        </span>
                        <span className="flex-1 text-fvp-text">{s.reason}</span>
                        <button onClick={() => addMarkers([s])} className="px-2 py-0.5 border border-fvp-border rounded hover:bg-fvp-surface2 text-fvp-text shrink-0">
                          + marker
                        </button>
                      </li>
                    ))}
                  </ul>
                )}
              </section>

              {/* Custom AutoSnip terms for this movie */}
              <section className="mb-4">
                <div className="text-[10px] uppercase tracking-wider text-fvp-muted mb-1.5">
                  Your AutoSnip terms for this movie ({terms.length})
                </div>
                {terms.length === 0 ? (
                  <div className="text-fvp-muted">
                    None yet. Use <span className="text-fvp-text">+ AutoSnip</span> on a checklist item to have
                    AutoSnip flag a word or phrase from it (e.g. a euphemism the standard word lists miss).
                  </div>
                ) : (
                  <div className="flex flex-wrap gap-1.5">
                    {terms.map((t) => {
                      const n = subtitleHits(subs, t.term).length;
                      return (
                        <span
                          key={t.term}
                          title={`${t.catName} — from: ${t.source}`}
                          className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded border border-fvp-border bg-fvp-bg text-fvp-text"
                        >
                          <span className="font-mono">{t.term}</span>
                          {subs.length > 0 && <span className="text-fvp-muted">· {n}</span>}
                          <button
                            onClick={() => updateTerms(terms.filter((x) => x.term !== t.term))}
                            className="text-fvp-muted hover:text-fvp-err ml-0.5"
                            aria-label={`Remove ${t.term}`}
                          >
                            ×
                          </button>
                        </span>
                      );
                    })}
                  </div>
                )}
              </section>

              {/* Checklist */}
              <section>
                <div className="text-[10px] uppercase tracking-wider text-fvp-muted mb-1.5">
                  Checklist — tick items off as you handle them
                </div>
                {guide.categories.map((c) => {
                  const done = c.items.filter((it) => checked.has(itemKey(c.id, it.text))).length;
                  const incomplete = c.expected_items > c.items.length;
                  return (
                    <details key={c.id} className="mb-2" open={c.items.length > 0 && c.items.length <= 12}>
                      <summary className="cursor-pointer text-fvp-text font-semibold py-0.5">
                        {c.name}{" "}
                        <span className="font-normal text-fvp-muted">
                          · {done}/{c.items.length} done
                          {incomplete && ` · IMDb lists ${c.expected_items} (couldn't load all)`}
                        </span>
                      </summary>
                      <ul className="mt-1 space-y-1 ml-1">
                        {c.items.map((it) => {
                          const k = itemKey(c.id, it.text);
                          const hidden = it.spoiler && !revealed.has(k);
                          return (
                            <li key={k} className={clsx("flex items-start gap-2", checked.has(k) && "opacity-50")}>
                              <input type="checkbox" checked={checked.has(k)} onChange={() => toggleChecked(k)} className="mt-0.5 accent-fvp-accent shrink-0" />
                              {hidden ? (
                                <button onClick={() => setRevealed((p) => new Set(p).add(k))} className="text-fvp-muted italic hover:text-fvp-text">
                                  Spoiler — click to show
                                </button>
                              ) : (
                                <span className={clsx("flex-1 text-fvp-text", checked.has(k) && "line-through")}>{it.text}</span>
                              )}
                              {!hidden && (() => {
                                const fromThis = terms.filter((t) => t.source === it.text).length;
                                return (
                                  <button
                                    onClick={() => setAddFor({ catId: c.id, catName: c.name, text: it.text })}
                                    title="Add a word or phrase from this item for AutoSnip to flag in this movie"
                                    className="shrink-0 px-1.5 py-0.5 text-[10px] border border-fvp-border rounded text-fvp-muted hover:text-fvp-accent hover:border-fvp-accent"
                                  >
                                    + AutoSnip{fromThis > 0 ? ` (${fromThis})` : ""}
                                  </button>
                                );
                              })()}
                            </li>
                          );
                        })}
                        {c.items.length === 0 && <li className="text-fvp-muted">No items.</li>}
                      </ul>
                    </details>
                  );
                })}
              </section>
            </>
          )}
        </div>
      </div>
      {addFor && (
        <AddTermsDialog
          item={addFor}
          subs={subs}
          existing={terms}
          onCancel={() => setAddFor(null)}
          onSave={(newTerms) => {
            updateTerms([...terms, ...newTerms]);
            setAddFor(null);
            if (newTerms.length > 0) {
              showToast(
                `AutoSnip will now flag ${newTerms.map((t) => `"${t.term}"`).join(", ")} in this movie.`,
                "info",
                4000,
              );
            }
          }}
        />
      )}
    </div>
  );
}

/**
 * "Add search terms to AutoSnip" — pick words from the guide item (click
 * them) or type your own. Each term shows how many subtitle lines it
 * matches right now, with a warning when it looks too broad.
 */
function AddTermsDialog({
  item,
  subs,
  existing,
  onCancel,
  onSave,
}: {
  item: { catId: string; catName: string; text: string };
  subs: SubtitleEntry[];
  existing: CustomTerm[];
  onCancel: () => void;
  onSave: (terms: CustomTerm[]) => void;
}) {
  const [input, setInput] = useState("");
  const existingSet = new Set(existing.map((t) => t.term.toLowerCase()));
  const parsed = Array.from(
    new Set(
      input
        .split(",")
        .map((s) => s.trim().toLowerCase().replace(/\s+/g, " "))
        .filter((s) => s.length > 0 && s.length <= 60),
    ),
  );
  const rows = parsed.map((term) => {
    const hits = subtitleHits(subs, term);
    return { term, hits, warn: breadthWarning(term, hits.length), dupe: existingSet.has(term) };
  });
  const addWord = (w: string) => {
    const clean = w.toLowerCase().replace(/^[^\p{L}\p{N}]+|[^\p{L}\p{N}']+$/gu, "");
    if (!clean) return;
    const list = input.split(",").map((s) => s.trim()).filter(Boolean);
    if (!list.map((s) => s.toLowerCase()).includes(clean)) list.push(clean);
    setInput(list.join(", "));
  };
  const toSave = rows.filter((r) => !r.dupe);

  return (
    <div className="fixed inset-0 bg-black/50 z-[60] flex items-center justify-center p-6" onClick={onCancel}>
      <div
        role="dialog"
        aria-modal="true"
        className="bg-fvp-surface border border-fvp-border rounded-lg shadow-2xl p-5 w-full max-w-[560px] text-xs"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="text-sm font-semibold text-fvp-text mb-1">Add search terms to AutoSnip</div>
        <div className="text-[11px] text-fvp-muted mb-3">
          AutoSnip will <span className="text-fvp-text">flag</span> (not cut) subtitle lines containing these, for this
          movie only, under &ldquo;IMDb guide: {item.catName}&rdquo;.
        </div>

        <div className="text-[10px] uppercase tracking-wider text-fvp-muted mb-1">From the guide — click words to add</div>
        <div className="p-2 rounded border border-fvp-border bg-fvp-bg leading-relaxed mb-3">
          {item.text.split(/(\s+)/).map((w, i) =>
            /\s+/.test(w) ? (
              <span key={i}>{w}</span>
            ) : (
              <button key={i} onClick={() => addWord(w)} className="text-fvp-text hover:bg-fvp-accent/25 hover:text-fvp-accent rounded px-0.5">
                {w}
              </button>
            ),
          )}
        </div>

        <label
          className="block text-[10px] uppercase tracking-wider text-fvp-muted mb-1 cursor-help"
          title={
            "Terms match WHOLE words: “convulsing” won’t catch “convulsed”.\n" +
            "End a word with * to match every word starting with it:\n" +
            "“convuls*” → convulsing, convulsed, convulsion.\n" +
            "Phrases (with spaces) match that exact wording."
          }
        >
          Terms (comma-separated; phrases allowed) ⓘ
        </label>
        <input
          autoFocus
          value={input}
          onChange={(e) => setInput(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && toSave.length > 0) {
              e.preventDefault();
              onSave(toSave.map((r) => ({ term: r.term, catId: item.catId, catName: item.catName, source: item.text })));
            }
            if (e.key === "Escape") onCancel();
          }}
          placeholder="e.g. convuls*, strange piece"
          className="w-full bg-fvp-bg border border-fvp-border focus:border-fvp-accent rounded px-2 py-1.5 text-sm text-fvp-text outline-none mb-2"
        />

        <div className="text-[11px] text-fvp-warn/90 bg-fvp-warn/10 border border-fvp-warn/30 rounded px-2 py-1.5 mb-3">
          Be specific. A distinctive word or exact phrase from the scene (&ldquo;convulsing&rdquo;, &ldquo;strange
          piece&rdquo;) works well; everyday words (&ldquo;piece&rdquo;, &ldquo;strange&rdquo;) will flag dozens of
          innocent lines.
        </div>

        <div className="text-[11px] text-fvp-muted bg-fvp-bg border border-fvp-border rounded px-2 py-1.5 mb-3 leading-relaxed">
          <span className="text-fvp-text">Whole words only:</span> &ldquo;convulsing&rdquo; won&apos;t catch
          &ldquo;convulsed&rdquo;. To catch every form, end the word with <span className="font-mono text-fvp-text">*</span>{" "}
          — <span className="font-mono text-fvp-text">convuls*</span> matches convulsing, convulsed, convulsion. Keep the
          part before the * long enough to stay specific (&ldquo;con*&rdquo; would match hundreds of words).
        </div>

        {rows.length > 0 && (
          <ul className="space-y-1 mb-3">
            {rows.map((r) => (
              <li key={r.term} className="flex items-start gap-2">
                <span className="font-mono text-fvp-text">{r.term}</span>
                <span className="text-fvp-muted">
                  {subs.length === 0
                    ? "(load subtitles to preview)"
                    : `— ${r.hits.length} line${r.hits.length === 1 ? "" : "s"} in the subtitles`}
                </span>
                {r.dupe && <span className="text-fvp-muted">· already added</span>}
                {r.warn && !r.dupe && <span className="text-fvp-warn">· ⚠ {r.warn}</span>}
                {subs.length > 0 && r.hits.length === 0 && !r.dupe && (
                  <span className="text-fvp-muted">· not in these subs (may be unsubtitled or worded differently)</span>
                )}
              </li>
            ))}
          </ul>
        )}

        <div className="flex justify-end gap-2">
          <button onClick={onCancel} className="px-3 py-1.5 text-fvp-text hover:bg-fvp-surface2 rounded">
            Cancel
          </button>
          <button
            disabled={toSave.length === 0}
            onClick={() =>
              onSave(toSave.map((r) => ({ term: r.term, catId: item.catId, catName: item.catName, source: item.text })))
            }
            className="px-3 py-1.5 bg-fvp-accent text-white rounded disabled:opacity-30"
          >
            Add {toSave.length || ""} term{toSave.length === 1 ? "" : "s"}
          </button>
        </div>
      </div>
    </div>
  );
}

/** Animated "working on it" state while the background fetch runs. */
function FetchingGuide({ tt }: { tt: string }) {
  const [secs, setSecs] = useState(0);
  useEffect(() => {
    const t = window.setInterval(() => setSecs((n) => n + 1), 1000);
    return () => window.clearInterval(t);
  }, []);
  return (
    <div className="py-10 flex flex-col items-center gap-3 text-center">
      <span className="inline-block w-8 h-8 border-[3px] border-fvp-border border-t-fvp-accent rounded-full animate-spin" />
      <div className="text-fvp-text text-sm font-semibold">Fetching IMDb&apos;s parents guide…</div>
      <div className="text-fvp-muted tabular-nums">{secs}s · {tt}</div>
      <div className="text-fvp-muted max-w-md leading-relaxed">
        Usually 5–15 seconds. The first time in a while, IMDb runs a quick browser check, so it can take up to
        about a minute (FVP retries automatically).
      </div>
    </div>
  );
}
