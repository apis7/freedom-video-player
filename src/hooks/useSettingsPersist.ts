import { useEffect } from "react";
import { useAppStore } from "../state/appStore";
import { DEFAULT_CATEGORIES } from "../state/categories";

const KEY = "fvp.settings.v1";
const DEBOUNCE_MS = 400;

interface PersistedSettings {
  autosaveDraft?: boolean;
  jumpPlayheadOnSnipSelect?: boolean;
  libraryEnabled?: boolean;
  customCategories?: string[];
  autoSnipLanguage?: string;
  autoSnipPadBeforeMs?: number;
  autoSnipPadAfterMs?: number;
  customHotkeys?: Record<string, string>;
  dontShowBeepShortenWarning?: boolean;
  lastBeepLevelDb?: number | null;
  rememberedSaveTargets?: Record<string, string>;
  authorHandle?: string | null;
  playerShowProfileIcon?: boolean;
  playerShowPathOnStart?: boolean;
  playerShowAgendaNotice?: boolean;
  cleanSubtitles?: boolean;
  playerBackgroundOverlay?: boolean;
  weatherZip?: string;
  googleCseApiKey?: string;
  googleCseId?: string;
  fmrSummary?: import("../state/types").FmrSummary | null;
}

/**
 * Persist a small slice of app state to localStorage so user preferences
 * survive restarts: autosave toggle, jump-on-snip-select preference, library
 * folder + recursive flag, custom categories.
 *
 * Per-file working state (snips, markers, flags, current file) is NOT
 * persisted here — those have their own sidecar files (.fvp-draft.json).
 */
export function useSettingsPersist() {
  useEffect(() => {
    // Load + apply on mount.
    try {
      const raw = window.localStorage.getItem(KEY);
      if (raw) {
        const parsed = JSON.parse(raw) as PersistedSettings;
        useAppStore.setState((s) => ({
          autosaveDraft: parsed.autosaveDraft ?? s.autosaveDraft,
          jumpPlayheadOnSnipSelect:
            parsed.jumpPlayheadOnSnipSelect ?? s.jumpPlayheadOnSnipSelect,
          libraryEnabled: parsed.libraryEnabled ?? s.libraryEnabled,
          // Drop custom entries that are now built-in (e.g. "blasphemy"),
          // so they don't show up twice.
          customCategories: (parsed.customCategories ?? s.customCategories).filter(
            (c) => !DEFAULT_CATEGORIES.includes(c),
          ),
          autoSnipLanguage: parsed.autoSnipLanguage ?? s.autoSnipLanguage,
          autoSnipPadBeforeMs:
            parsed.autoSnipPadBeforeMs ?? s.autoSnipPadBeforeMs,
          autoSnipPadAfterMs: parsed.autoSnipPadAfterMs ?? s.autoSnipPadAfterMs,
          customHotkeys: parsed.customHotkeys ?? s.customHotkeys,
          dontShowBeepShortenWarning:
            parsed.dontShowBeepShortenWarning ?? s.dontShowBeepShortenWarning,
          lastBeepLevelDb: parsed.lastBeepLevelDb ?? s.lastBeepLevelDb,
          rememberedSaveTargets: parsed.rememberedSaveTargets ?? s.rememberedSaveTargets,
          authorHandle: parsed.authorHandle ?? s.authorHandle,
          playerShowProfileIcon:
            parsed.playerShowProfileIcon ?? s.playerShowProfileIcon,
          playerShowPathOnStart:
            parsed.playerShowPathOnStart ?? s.playerShowPathOnStart,
          playerShowAgendaNotice:
            parsed.playerShowAgendaNotice ?? s.playerShowAgendaNotice,
          cleanSubtitles: parsed.cleanSubtitles ?? s.cleanSubtitles,
          playerBackgroundOverlay:
            parsed.playerBackgroundOverlay ?? s.playerBackgroundOverlay,
          weatherZip: parsed.weatherZip ?? s.weatherZip,
          googleCseApiKey: parsed.googleCseApiKey ?? s.googleCseApiKey,
          googleCseId: parsed.googleCseId ?? s.googleCseId,
          fmrSummary: parsed.fmrSummary ?? s.fmrSummary,
        }));
      }
    } catch {
      // localStorage unavailable / parse failed — keep defaults.
    }

    // Save on change (debounced).
    let timer: ReturnType<typeof setTimeout> | null = null;
    let lastSerialized = "";
    const unsub = useAppStore.subscribe((state, prev) => {
      const relevantChanged =
        state.autosaveDraft !== prev.autosaveDraft ||
        state.jumpPlayheadOnSnipSelect !== prev.jumpPlayheadOnSnipSelect ||
        state.libraryEnabled !== prev.libraryEnabled ||
        state.customCategories !== prev.customCategories ||
        state.autoSnipLanguage !== prev.autoSnipLanguage ||
        state.autoSnipPadBeforeMs !== prev.autoSnipPadBeforeMs ||
        state.autoSnipPadAfterMs !== prev.autoSnipPadAfterMs ||
        state.customHotkeys !== prev.customHotkeys ||
        state.dontShowBeepShortenWarning !== prev.dontShowBeepShortenWarning ||
        state.lastBeepLevelDb !== prev.lastBeepLevelDb ||
        state.rememberedSaveTargets !== prev.rememberedSaveTargets ||
        state.authorHandle !== prev.authorHandle ||
        state.playerShowProfileIcon !== prev.playerShowProfileIcon ||
        state.playerShowPathOnStart !== prev.playerShowPathOnStart ||
        state.playerShowAgendaNotice !== prev.playerShowAgendaNotice ||
        state.cleanSubtitles !== prev.cleanSubtitles ||
        state.playerBackgroundOverlay !== prev.playerBackgroundOverlay ||
        state.weatherZip !== prev.weatherZip ||
        state.googleCseApiKey !== prev.googleCseApiKey ||
        state.googleCseId !== prev.googleCseId ||
        state.fmrSummary !== prev.fmrSummary;
      if (!relevantChanged) return;

      const payload: PersistedSettings = {
        autosaveDraft: state.autosaveDraft,
        jumpPlayheadOnSnipSelect: state.jumpPlayheadOnSnipSelect,
        libraryEnabled: state.libraryEnabled,
        customCategories: state.customCategories,
        autoSnipLanguage: state.autoSnipLanguage,
        autoSnipPadBeforeMs: state.autoSnipPadBeforeMs,
        autoSnipPadAfterMs: state.autoSnipPadAfterMs,
        customHotkeys: state.customHotkeys,
        dontShowBeepShortenWarning: state.dontShowBeepShortenWarning,
        lastBeepLevelDb: state.lastBeepLevelDb,
        rememberedSaveTargets: state.rememberedSaveTargets,
        authorHandle: state.authorHandle,
        playerShowProfileIcon: state.playerShowProfileIcon,
        playerShowPathOnStart: state.playerShowPathOnStart,
        playerShowAgendaNotice: state.playerShowAgendaNotice,
        cleanSubtitles: state.cleanSubtitles,
        playerBackgroundOverlay: state.playerBackgroundOverlay,
        weatherZip: state.weatherZip,
        googleCseApiKey: state.googleCseApiKey,
        googleCseId: state.googleCseId,
        fmrSummary: state.fmrSummary,
      };
      const json = JSON.stringify(payload);
      if (json === lastSerialized) return;
      lastSerialized = json;
      if (timer) clearTimeout(timer);
      timer = setTimeout(() => {
        try {
          window.localStorage.setItem(KEY, json);
        } catch {}
      }, DEBOUNCE_MS);
    });

    return () => {
      if (timer) clearTimeout(timer);
      unsub();
    };
  }, []);
}
