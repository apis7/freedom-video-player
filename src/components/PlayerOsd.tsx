import { useAppStore } from "../state/appStore";
import { fmtTime } from "../controller/playerAdjust";

/**
 * On-screen display (toggle with `I`). A compact translucent panel, top-left
 * of the video, showing the filename, elapsed / total time, play state, and
 * any non-default speed / sync offsets. Purely informational — pointer
 * events pass through so it never blocks clicks on the video.
 */
export function PlayerOsd() {
  const visible = useAppStore((s) => s.osdVisible);
  const currentFile = useAppStore((s) => s.currentFile);
  const position = useAppStore((s) => s.position);
  const duration = useAppStore((s) => s.duration);
  const playing = useAppStore((s) => s.playing);
  const speed = useAppStore((s) => s.playbackSpeed);
  const subDelayMs = useAppStore((s) => s.subDelayMs);
  const audioDelayMs = useAppStore((s) => s.audioDelayMs);

  if (!visible || !currentFile) return null;

  const name = currentFile.split(/[\\/]/).pop() ?? currentFile;
  const extras: string[] = [];
  if (speed !== 1) extras.push(`${speed}×`);
  if (subDelayMs !== 0) extras.push(`sub ${subDelayMs > 0 ? "+" : ""}${subDelayMs}ms`);
  if (audioDelayMs !== 0) extras.push(`audio ${audioDelayMs > 0 ? "+" : ""}${audioDelayMs}ms`);

  return (
    <div className="absolute top-3 left-3 z-20 pointer-events-none max-w-[70%]">
      <div className="bg-black/65 text-white rounded px-3 py-2 shadow-lg backdrop-blur-sm">
        <div className="text-xs font-medium truncate">{name}</div>
        <div className="text-[11px] font-mono mt-0.5 opacity-90">
          {playing ? "▶" : "❚❚"} {fmtTime(position * 1000)} / {fmtTime(duration * 1000)}
          {extras.length > 0 && <span className="ml-2 opacity-80">{extras.join("  ")}</span>}
        </div>
      </div>
    </div>
  );
}
