import { openExternalUrl } from "../utils/openExternalUrl";

/**
 * Backup path for the TMDb pickers: when search can't find a movie, the
 * user Googles it (restricted to TMDb movie pages — Google finds obscure /
 * common-word titles far better than TMDb's own search), opens the right
 * result, and pastes the page link into the search box.
 */
export function TmdbManualHint({ query }: { query: string }) {
  const open = () => {
    const q = query.trim();
    const terms = q && !/^https?:\/\//i.test(q) ? `${q} ` : "";
    const url = `https://www.google.com/search?q=${encodeURIComponent(`${terms}site:themoviedb.org/movie`)}`;
    void openExternalUrl(url, { trustedHostSuffixes: ["google.com"] });
  };
  return (
    <div className="text-[10px] text-fvp-muted mt-1.5 leading-snug">
      Can&apos;t find it?{" "}
      <button onClick={open} className="text-fvp-accent hover:underline">
        Find it on Google
      </button>{" "}
      (tip: add the director or year), open the themoviedb.org result, then paste its link
      here. An IMDb link works too.
    </div>
  );
}
