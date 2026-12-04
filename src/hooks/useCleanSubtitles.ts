import { useEffect } from "react";
import { useAppStore } from "../state/appStore";
import { subtitlesIpc } from "../ipc";
import { isCleanSubtitlePath, type SubtitleTrack } from "../ipc/subtitles";
import type { Snip, SubtitleAllow } from "../ipc/types";
import { subtitleEntriesSource, refreshSubtitleTracks } from "../utils/addSubtitleFlow";
import { applyMasks, findFlags, type CleanTerm } from "../utils/cleanSubtitles";
import type { AppState } from "../state/types";

/**
 * Clean subtitles — keeps the subtitles on screen free of listed words and
 * of words spoken under muted audio (see utils/cleanSubtitles.ts).
 *
 * Text subtitles: whenever the source subtitles, the snips, the Allow list,
 * the subtitle delay or the setting change, a cleaned copy is written to a
 * temp file (never next to the video) and shown in place of the source
 * track. The timeline, AutoSnip and the subtitle editor keep reading the
 * source's real text. Turning the setting off puts the source track back.
 *
 * Picture subtitles (Blu-ray / DVD rips) have no text to edit: while a
 * muting snip plays they are hidden instead.
 */

const LANG3: Record<string, string> = { eng: "en", spa: "es", fre: "fr", fra: "fr", ger: "de", deu: "de" };
function langOf(t: SubtitleTrack | undefined): string | null {
  const l = t?.lang?.toLowerCase();
  if (!l) return null;
  return LANG3[l] ?? (l.length === 2 ? l : null);
}

const MUTING = new Set(["silence", "beep", "mute_dialogue", "audio_blur", "audio_replace"]);

function activeSnipsAndAllows(s: AppState): { snips: Snip[]; allows: SubtitleAllow[] } {
  if (s.mode === "creator") return { snips: s.snips, allows: s.subtitleAllows };
  const active = s.detectedProfiles.filter((p) => p.active);
  return {
    snips: active.flatMap((p) => p.profile.payload.snips),
    allows: [...active.flatMap((p) => p.profile.payload.subtitle_allows ?? []), ...s.subtitleAllows],
  };
}

export function useCleanSubtitles() {
  useEffect(() => {
    const termCache = new Map<string, CleanTerm[]>();
    let timer: number | undefined;
    let running = false;
    let again = false;
    let lastWritten = "";
    let cleanPath: string | null = null;
    let cleanPathFor: string | null = null;
    // Picture-subtitle fallback state.
    let pictureMode = false;
    let hiddenByUs = false;

    const terms = async (lang: string | null): Promise<CleanTerm[]> => {
      const key = lang ?? "en";
      const hit = termCache.get(key);
      if (hit) return hit;
      const t = await subtitlesIpc.cleanTerms(key);
      termCache.set(key, t);
      return t;
    };

    const restoreSource = async (tracks: SubtitleTrack[], source: string | null) => {
      const shown = tracks.find((t) => t.selected);
      if (!shown || !isCleanSubtitlePath(shown.external_filename)) return;
      if (source?.startsWith("embedded:")) {
        await subtitlesIpc.setTrack(Number(source.slice(9)));
      } else if (source) {
        await subtitlesIpc.replace(source, shown.external_filename);
      }
      lastWritten = "";
      await refreshSubtitleTracks();
    };

    const run = async () => {
      const s = useAppStore.getState();
      const video = s.currentFile;
      if (!video) return;
      const source = subtitleEntriesSource();
      const tracks = s.subtitleTracks;
      const shown = tracks.find((t) => t.selected);

      if (!s.cleanSubtitles) {
        pictureMode = false;
        if (s.cleanSubsMasked !== 0 || s.cleanSubsFlags.length > 0) {
          useAppStore.setState({ cleanSubsMasked: 0, cleanSubsFlags: [] });
        }
        await restoreSource(tracks, source);
        return;
      }

      // Picture subtitles: an embedded track selected, extraction finished
      // and found no text.
      pictureMode =
        !!shown && !shown.external && s.subtitleEntries.length === 0 && !s.extractingSubtitles;

      if (!source || s.subtitleEntries.length === 0) {
        if (s.cleanSubsFlags.length > 0) useAppStore.setState({ cleanSubsMasked: 0, cleanSubsFlags: [] });
        return;
      }

      const sourceTrack = source.startsWith("embedded:")
        ? tracks.find((t) => !t.external && t.id === Number(source.slice(9)))
        : tracks.find((t) => t.external_filename === source);
      const { snips, allows } = activeSnipsAndAllows(s);
      const flags = findFlags(s.subtitleEntries, await terms(langOf(sourceTrack)), snips, allows, s.subDelayMs);
      const cleaned = applyMasks(s.subtitleEntries, flags);
      const masked = flags.filter((f) => !f.allowed).length;
      useAppStore.setState({ cleanSubsMasked: masked, cleanSubsFlags: flags });

      if (useAppStore.getState().currentFile !== video) return;
      if (cleanPathFor !== video) {
        cleanPath = await subtitlesIpc.cleanPath(video);
        cleanPathFor = video;
        lastWritten = "";
      }
      const body = JSON.stringify(cleaned);
      const cleanShown = !!shown && isCleanSubtitlePath(shown.external_filename);
      if (body === lastWritten && cleanShown) return;
      // Nothing selected (subtitles switched off): don't force them on.
      if (!shown) return;
      if (body !== lastWritten) {
        await subtitlesIpc.writeFile(cleanPath!, cleaned);
        await subtitlesIpc.replace(cleanPath!, cleanPath);
        lastWritten = body;
        console.log(`[fvp:clean-subs] showing cleaned copy: ${masked} masked, ${flags.length - masked} allowed`);
      } else {
        // The viewer re-selected the source track: show the cleaned copy again.
        const clean = tracks.find((t) => isCleanSubtitlePath(t.external_filename));
        if (clean) await subtitlesIpc.setTrack(clean.id);
      }
      await refreshSubtitleTracks();
    };

    const kick = () => {
      if (running) {
        again = true;
        return;
      }
      running = true;
      void run()
        .catch((err) => console.warn("[fvp:clean-subs] failed:", err))
        .finally(() => {
          running = false;
          if (again) {
            again = false;
            schedule();
          }
        });
    };
    const schedule = () => {
      window.clearTimeout(timer);
      timer = window.setTimeout(kick, 300);
    };

    const unsub = useAppStore.subscribe((s, p) => {
      if (
        s.subtitleEntries !== p.subtitleEntries ||
        s.subtitleTracks !== p.subtitleTracks ||
        s.snips !== p.snips ||
        s.detectedProfiles !== p.detectedProfiles ||
        s.subtitleAllows !== p.subtitleAllows ||
        s.cleanSubtitles !== p.cleanSubtitles ||
        s.subDelayMs !== p.subDelayMs ||
        s.currentFile !== p.currentFile ||
        s.mode !== p.mode ||
        s.extractingSubtitles !== p.extractingSubtitles
      ) {
        if (s.currentFile !== p.currentFile) {
          lastWritten = "";
          hiddenByUs = false;
        }
        schedule();
      }

      // Picture subtitles: hide them while a muting snip plays.
      if (s.position !== p.position && pictureMode && s.cleanSubtitles) {
        const ms = s.position * 1000;
        const { snips } = activeSnipsAndAllows(s);
        const inMute = snips.some((x) => MUTING.has(x.action.type) && ms >= x.start_ms && ms < x.end_ms);
        if (inMute && !hiddenByUs && s.subtitleVisible) {
          hiddenByUs = true;
          void subtitlesIpc.setVisibility(false).catch(() => {});
        } else if (!inMute && hiddenByUs) {
          hiddenByUs = false;
          void subtitlesIpc.setVisibility(true).catch(() => {});
        }
      }
    });
    schedule();
    return () => {
      window.clearTimeout(timer);
      unsub();
      if (hiddenByUs) void subtitlesIpc.setVisibility(true).catch(() => {});
    };
  }, []);
}
