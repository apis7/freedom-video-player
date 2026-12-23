import { create } from "zustand";

/**
 * In-app, FVP-themed confirm / alert dialogs (rendered by <DialogHost/>).
 * Nothing in FVP should open a native OS dialog for a yes/no or a notice.
 *
 * Why not `window.confirm`: in Tauri the dialog plugin replaces
 * window.confirm with an ASYNC function, so `if (!window.confirm(...))`
 * received a Promise (truthy) and never stopped. askConfirm returns a real
 * answer — ALWAYS await it.
 */

export interface DialogRequest {
  id: number;
  kind: "confirm" | "alert";
  title: string;
  message: string;
  okLabel: string;
  cancelLabel: string;
  tone: "info" | "warning" | "error";
  /** OK destroys or discards something: Cancel becomes the friendly
   *  default (focused, Enter), and OK is visually de-emphasised. */
  destructive: boolean;
  resolve: (ok: boolean) => void;
}

interface DialogQueue {
  queue: DialogRequest[];
  push: (r: DialogRequest) => void;
  finish: (id: number, ok: boolean) => void;
}

let nextId = 1;

export const useDialogQueue = create<DialogQueue>((set, get) => ({
  queue: [],
  push: (r) => set((s) => ({ queue: [...s.queue, r] })),
  finish: (id, ok) => {
    const r = get().queue.find((x) => x.id === id);
    set((s) => ({ queue: s.queue.filter((x) => x.id !== id) }));
    r?.resolve(ok);
  },
}));

export function askConfirm(
  message: string,
  opts: {
    title?: string;
    okLabel?: string;
    cancelLabel?: string;
    kind?: "info" | "warning" | "error";
    /** OK deletes / discards: Enter = Cancel, OK button de-emphasised. */
    destructive?: boolean;
  } = {},
): Promise<boolean> {
  return new Promise((resolve) => {
    useDialogQueue.getState().push({
      id: nextId++,
      kind: "confirm",
      title: opts.title ?? "Are you sure?",
      message,
      okLabel: opts.okLabel ?? "OK",
      cancelLabel: opts.cancelLabel ?? "Cancel",
      tone: opts.kind ?? "warning",
      destructive: opts.destructive ?? false,
      resolve,
    });
  });
}

/** Themed replacement for alert(). Resolves when dismissed. */
export function showNotice(message: string, title = "Freedom Video Player"): Promise<void> {
  return new Promise((resolve) => {
    useDialogQueue.getState().push({
      id: nextId++,
      kind: "alert",
      title,
      message,
      okLabel: "OK",
      cancelLabel: "",
      tone: "info",
      destructive: false,
      resolve: () => resolve(),
    });
  });
}

/**
 * Safety net: any remaining `window.confirm(...)` FAILS SAFE (= Cancel),
 * logged loudly so a missed call site shows up in the debug console; and
 * `alert(...)` shows the themed notice instead of a native box.
 */
export function installConfirmSafetyNet(): void {
  window.confirm = (message?: string) => {
    console.error(
      `window.confirm() is not usable in FVP (it can't wait for the answer) — treated as Cancel. ` +
        `Use askConfirm(). Message: ${String(message ?? "").slice(0, 120)}`,
    );
    return false;
  };
  window.alert = (message?: unknown) => {
    void showNotice(String(message ?? ""));
  };
}
