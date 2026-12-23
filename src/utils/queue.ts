import { useAppStore } from "../state/appStore";
import { playback } from "../ipc";
import { openVideoPath } from "./openFileFlow";
import { isScrubbing, onceScrubEnds } from "./navGuard";

/**
 * Player-mode play queue. On opening a file we populate `queue` with the
 * playable media in the same folder (backend `list_sibling_media`, natural
 * sort). Next/Previous and end-of-file auto-advance walk the queue honouring
 * shuffle + repeat.
 */

export async function buildQueueForFile(path: string): Promise<void> {
  try {
    const files = await playback.listSiblingMedia(path);
    const idx = files.findIndex((f) => f === path);
    if (idx < 0) {
      useAppStore.setState({ queue: [path], queueIndex: 0 });
      return;
    }
    useAppStore.setState({ queue: files, queueIndex: idx });
  } catch {
    useAppStore.setState({ queue: [path], queueIndex: 0 });
  }
}

/** Load the queue entry at `index` without rebuilding the queue. */
export async function playQueueIndex(index: number): Promise<void> {
  const { queue } = useAppStore.getState();
  if (index < 0 || index >= queue.length) return;
  useAppStore.setState({ queueIndex: index });
  await openVideoPath(queue[index]!, {
    targetMode: "player",
    autoPlay: true,
    keepQueue: true,
  });
}

function nextIndex(): number | null {
  const { queue, queueIndex, shuffle, repeatMode } = useAppStore.getState();
  if (queue.length === 0) return null;
  if (shuffle) {
    if (queue.length === 1) return repeatMode === "all" ? 0 : null;
    // Pick a different random index than the current one.
    let r = queueIndex;
    for (let i = 0; i < 20 && r === queueIndex; i++) {
      r = Math.floor(Math.random() * queue.length);
    }
    return r;
  }
  const n = queueIndex + 1;
  if (n < queue.length) return n;
  return repeatMode === "all" ? 0 : null;
}

function prevIndex(): number | null {
  const { queue, queueIndex } = useAppStore.getState();
  if (queue.length === 0) return null;
  const p = queueIndex - 1;
  return p >= 0 ? p : queue.length - 1; // wrap to end
}

export async function queueNext(): Promise<void> {
  // Agenda Notice up: Next skips the notice and starts the movie.
  if (useAppStore.getState().agendaPlaying) {
    window.dispatchEvent(new CustomEvent("fvp:agenda-control", { detail: "skip" }));
    return;
  }
  const n = nextIndex();
  if (n !== null) await playQueueIndex(n);
}

export async function queuePrev(): Promise<void> {
  const p = prevIndex();
  if (p !== null) await playQueueIndex(p);
}

/** Called when libmpv reports end-of-file. Honours the repeat mode. */
let eofWaitingForScrub = false;
/** Counts EOFs acted on, so the post-scrub check can't act on one twice. */
let eofHandled = 0;

export async function onQueueEof(): Promise<void> {
  // Only auto-advance during normal Player-mode playback.
  if (useAppStore.getState().mode !== "player") return;
  // The user is dragging the seek bar (keyframe seeks touched the end):
  // decide once they let go — only if the release left playback at the end.
  if (isScrubbing()) {
    if (!eofWaitingForScrub) {
      eofWaitingForScrub = true;
      onceScrubEnds(() => {
        eofWaitingForScrub = false;
        const handledAtRelease = eofHandled;
        // Give libmpv a moment to report eof-reached for the final seek
        // (if it reports a fresh one, that call acts and this one doesn't).
        setTimeout(() => {
          void import("../hooks/useMpvEventBridge").then((m) => {
            if (eofHandled === handledAtRelease && m.isEofReached() && !isScrubbing()) {
              void onQueueEof();
            }
          });
        }, 300);
      });
    }
    return;
  }
  eofHandled++;
  const { repeatMode } = useAppStore.getState();
  if (repeatMode === "one") {
    await playback.seek(0);
    await playback.play();
    return;
  }
  const n = nextIndex();
  if (n !== null) await playQueueIndex(n);
  // else: no next + not repeat-all → leave paused on the last frame.
}
