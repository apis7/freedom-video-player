import { confirm as pluginConfirm } from "@tauri-apps/plugin-dialog";

/**
 * Ask the user to confirm. ALWAYS await this.
 *
 * Why not `window.confirm`: in Tauri the dialog plugin replaces
 * window.confirm with an ASYNC function, so `if (!window.confirm(...))`
 * received a Promise (truthy) and never stopped — every "Are you sure?" in
 * FVP silently went ahead. This helper returns a real answer; any failure
 * (plugin error, permission) counts as Cancel, never as OK.
 */
export async function askConfirm(
  message: string,
  opts: { title?: string; okLabel?: string; cancelLabel?: string; kind?: "info" | "warning" | "error" } = {},
): Promise<boolean> {
  try {
    return await pluginConfirm(message, {
      title: opts.title ?? "Freedom Video Player",
      kind: opts.kind ?? "warning",
      okLabel: opts.okLabel,
      cancelLabel: opts.cancelLabel,
    });
  } catch (e) {
    console.error("askConfirm failed (treated as Cancel):", e);
    return false;
  }
}

/**
 * Safety net: make any remaining `window.confirm(...)` FAIL SAFE (= Cancel)
 * instead of the plugin's async version that reads as "OK". Logged loudly
 * so a missed call site shows up in the debug console.
 */
export function installConfirmSafetyNet(): void {
  window.confirm = (message?: string) => {
    console.error(
      `window.confirm() is not usable in FVP (it can't wait for the answer) — treated as Cancel. ` +
        `Use askConfirm(). Message: ${String(message ?? "").slice(0, 120)}`,
    );
    return false;
  };
}
