import { useEffect, useRef, useState } from "react";
import clsx from "clsx";
import { invoke } from "@tauri-apps/api/core";
import { useAppStore } from "../state/appStore";
import { libraryIpc } from "../ipc/library";

/**
 * Tiny FVP badge in the top-left of the video when a profile is
 * actively applying. Opt-in via Settings → Player Mode → "Show
 * profile-active icon on video" (default OFF). Stays out of the way
 * but signals "this video is being filtered" without taking up the
 * verbose top-right ProfileChip area.
 */
export function ProfileActiveIcon() {
  const enabled = useAppStore((s) => s.playerShowProfileIcon);
  const detected = useAppStore((s) => s.detectedProfiles);
  const abToggleOn = useAppStore((s) => s.abToggleOn);
  if (!enabled || !abToggleOn) return null;
  const anyActive = detected.some((p) => p.active);
  if (!anyActive) return null;
  return (
    <div
      className="absolute top-3 left-3 w-7 h-7 rounded-full bg-fvp-accent/85 border border-fvp-accent shadow flex items-center justify-center pointer-events-none"
      title="A profile is filtering this video"
    >
      <img
        src="/icon_96px.png"
        alt=""
        className="w-5 h-5 rounded-full select-none"
        draggable={false}
      />
    </div>
  );
}

/**
 * Brief overlay that fades in the movie file path when the user starts
 * a video from the very beginning. Opt-in via Settings → Player Mode →
 * "Show movie file path briefly on play" (default OFF). Visible for ~4s,
 * fades out over 1.5s. Only triggers on play-from-start (<1s) so resumes
 * don't pop up the path every time the user unpauses.
 */
export function MoviePathOverlay() {
  const enabled = useAppStore((s) => s.playerShowPathOnStart);
  const playing = useAppStore((s) => s.playing);
  const currentFile = useAppStore((s) => s.currentFile);
  const [visible, setVisible] = useState(false);
  const [fadingOut, setFadingOut] = useState(false);
  const prevPlayingRef = useRef(playing);

  useEffect(() => {
    const wasPlaying = prevPlayingRef.current;
    prevPlayingRef.current = playing;
    if (!enabled || !currentFile) return;
    if (!playing || wasPlaying) return;
    // Capture position at the moment play kicks off — must be a true
    // start, not a resume. Reading the store directly (rather than
    // including `position` in deps) means this effect only fires on
    // play-state transitions, not every frame's time-pos update.
    const startPos = useAppStore.getState().position;
    if (startPos >= 1.0) return;
    setVisible(true);
    setFadingOut(false);
    const fadeTimer = window.setTimeout(() => setFadingOut(true), 4000);
    const hideTimer = window.setTimeout(() => {
      setVisible(false);
      setFadingOut(false);
    }, 5500);
    return () => {
      window.clearTimeout(fadeTimer);
      window.clearTimeout(hideTimer);
    };
  }, [enabled, currentFile, playing]);

  if (!visible || !currentFile) return null;
  return (
    <div
      className={clsx(
        "absolute bottom-8 left-1/2 -translate-x-1/2 max-w-[80%] px-3 py-2",
        "bg-black/70 text-white text-xs font-mono rounded shadow pointer-events-none",
        "transition-opacity break-all text-center",
        fadingOut
          ? "opacity-0 duration-[1500ms]"
          : "opacity-100 duration-300",
      )}
    >
      {currentFile}
    </div>
  );
}

interface WeatherNow {
  temp_f: number | null;
  conditions: string | null;
  place: string | null;
}

/**
 * See-through date / time / weather panel for movies flagged
 * "Background" in the Library (fireplace, aquarium, scenery…).
 * Settings → Player Mode → "Date / time / weather on Background
 * movies" (default ON). Weather needs a US ZIP in the same section;
 * the backend caches it for 20 min, we re-ask every 10.
 */
export function BackgroundInfoOverlay() {
  const enabled = useAppStore((s) => s.playerBackgroundOverlay);
  const zip = useAppStore((s) => s.weatherZip);
  const currentFile = useAppStore((s) => s.currentFile);
  const [isBackground, setIsBackground] = useState(false);
  const [now, setNow] = useState(() => new Date());
  const [weather, setWeather] = useState<WeatherNow | null>(null);

  // Is the playing file a Background movie? Silent no-op when the
  // file isn't in the library.
  useEffect(() => {
    setIsBackground(false);
    if (!enabled || !currentFile) return;
    let cancelled = false;
    void (async () => {
      try {
        const fileId = await libraryIpc.findFileByPath(currentFile);
        if (cancelled || fileId == null) return;
        const row = await libraryIpc.getRow(fileId);
        if (!cancelled) setIsBackground(!!row?.identity.is_background);
      } catch {
        /* library unavailable — no overlay */
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [enabled, currentFile]);

  const show = enabled && isBackground && !!currentFile;

  useEffect(() => {
    if (!show) return;
    const t = window.setInterval(() => setNow(new Date()), 1000);
    return () => window.clearInterval(t);
  }, [show]);

  useEffect(() => {
    setWeather(null);
    if (!show || zip.length !== 5) return;
    let cancelled = false;
    const load = () =>
      invoke<WeatherNow | null>("weather_current", { zip })
        .then((w) => !cancelled && setWeather(w))
        .catch(() => {});
    void load();
    const t = window.setInterval(load, 10 * 60_000);
    return () => {
      cancelled = true;
      window.clearInterval(t);
    };
  }, [show, zip]);

  if (!show) return null;
  const wx = weather
    ? [weather.temp_f != null ? `${weather.temp_f}°F` : null, weather.conditions]
        .filter(Boolean)
        .join(" · ")
    : "";
  return (
    <div className="absolute top-12 left-3 px-4 py-3 rounded-lg bg-black/35 backdrop-blur-[2px] text-white pointer-events-none select-none shadow-lg">
      <div className="text-4xl font-light leading-none tabular-nums drop-shadow">
        {now.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })}
      </div>
      <div className="mt-1.5 text-sm text-white/85 drop-shadow">
        {now.toLocaleDateString([], { weekday: "long", month: "long", day: "numeric" })}
      </div>
      {wx && <div className="mt-1 text-sm text-white/85 drop-shadow">{wx}</div>}
      {weather?.place && <div className="text-[11px] text-white/55">{weather.place}</div>}
    </div>
  );
}
