/**
 * Library Networking Phase 2b — HTTP client for Client mode.
 *
 * When this install is configured as a Client, every library_* IPC
 * call routes through here instead of Tauri's local `invoke`. We hit
 * the configured Host at `POST /v1/ipc/<command>` with the X-FVP-Auth
 * header, serialize args as snake_case JSON (matching Tauri's auto-
 * conversion behavior on the local side), and return whatever the
 * Host sent back.
 *
 * Endpoint info comes from one of:
 *   - Settings.host_address + Settings.host_auth_token (user typed)
 *   - The home folder's host-discovery.json + auth-token files
 *     (read via `library_read_home_discovery` on boot)
 *
 * Phase 3 (next batch) layers in: snapshot of the last successful
 * list_items so the UI still renders something when the Host is
 * offline + a "library is read-only — Host is offline" banner.
 */

import { invoke } from "@tauri-apps/api/core";
import { useAppStore } from "../state/appStore";

/** Shown when the Host refuses a call because this device uses its
 *  read-only device key. */
export const READ_ONLY_KEY_MESSAGE =
  "This device has a read-only key — that action isn't allowed.";
let lastReadOnlyToastAt = 0;

interface Endpoint {
  url: string;
  token: string;
}

let cachedEndpoint: Endpoint | null = null;
let lastFailureAt: number | null = null;
let lastFailureMessage: string | null = null;
let lastSuccessAt: number | null = null;
// Bumped on every state change so React components can subscribe via
// useSyncExternalStore without polling. Cheap counter, monotonic.
let stateVersion = 0;
const stateListeners = new Set<() => void>();
function notify() {
  stateVersion += 1;
  for (const l of stateListeners) l();
}
export function subscribeHostState(cb: () => void): () => void {
  stateListeners.add(cb);
  return () => {
    stateListeners.delete(cb);
  };
}
export function getHostStateVersion(): number {
  return stateVersion;
}

export function setHostEndpoint(e: Endpoint | null) {
  cachedEndpoint = e;
  if (e) {
    lastFailureAt = null;
    lastFailureMessage = null;
  }
  // Don't reset lastSuccessAt — it's per-session, useful for the
  // "have we ever connected" check that decides lockout vs banner.
  notify();
}
export function getHostEndpoint(): Endpoint | null {
  return cachedEndpoint;
}

/**
 * Three-state connectivity for the UI:
 *   - "ready"   : recent success, no recent failure → normal Library.
 *   - "stale"   : we had a success this session, but the most recent
 *                 call failed → show banner over working stale data.
 *   - "offline" : never successfully connected this session (or no
 *                 endpoint configured at all) → show LOCKOUT in
 *                 Client mode; we have nothing reliable to render.
 */
export type HostConnectivity = "ready" | "stale" | "offline";

export function getHostConnectivity(): HostConnectivity {
  if (!cachedEndpoint) return "offline";
  if (lastSuccessAt === null) return "offline";
  if (lastFailureAt !== null && lastFailureAt > lastSuccessAt) {
    return "stale";
  }
  return "ready";
}

export function getHostHealth(): {
  connectivity: HostConnectivity;
  lastFailureAt: number | null;
  lastFailureMessage: string | null;
  lastSuccessAt: number | null;
} {
  return {
    connectivity: getHostConnectivity(),
    lastFailureAt,
    lastFailureMessage,
    lastSuccessAt,
  };
}

/** Record a successful contact with the Host outside clientCall (e.g. the
 *  banner's Retry health check): clears the failure marker and stamps
 *  lastSuccessAt exactly like a successful Host call does. */
export function markHostReachable() {
  lastFailureAt = null;
  lastFailureMessage = null;
  lastSuccessAt = Date.now();
  notify();
}

/** Reset success state — used by App.tsx boot wiring so we always
 *  re-establish a successful call on launch before counting as
 *  connected. */
export function resetHostHealth() {
  lastSuccessAt = null;
  lastFailureAt = null;
  lastFailureMessage = null;
  notify();
}

/** Convert camelCase keys to snake_case so the Host dispatcher (which
 *  reads args as snake_case to match the underlying Tauri commands)
 *  can find each field. Cheap; non-recursive (args are flat). */
function toSnakeCase(
  o: Record<string, unknown> | undefined,
): Record<string, unknown> {
  if (!o) return {};
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(o)) {
    const sc = k.replace(/[A-Z]/g, (m) => "_" + m.toLowerCase());
    out[sc] = v;
  }
  return out;
}

/** Per-call timeout so a hung Host (asleep NAS, dropped Wi-Fi) can't
 *  leave the UI waiting forever. Known-heavy commands get longer. */
const DEFAULT_TIMEOUT_MS = 15_000;
const HEAVY_TIMEOUT_MS = 90_000;
const HEAVY_COMMANDS = new Set([
  "list_items",
  "find_duplicates",
  "find_probable_pairs",
  "find_possible_duplicates",
  "analytics",
  "rescan_all",
  "rescan_folder",
  "remove_files",
  "trash_files",
  "remove_broken_links",
  "transfer_curation",
  "smart_tmdb_search",
]);

/**
 * Hit the Host's `POST /v1/ipc/<command>` endpoint. Returns the
 * parsed JSON response on success; throws on network failure,
 * non-2xx status, or auth rejection.
 */
export async function clientCall<T>(
  command: string,
  args?: Record<string, unknown>,
): Promise<T> {
  if (!cachedEndpoint) {
    throw new Error(
      `Client mode but no Host endpoint set (command: ${command})`,
    );
  }
  const { url, token } = cachedEndpoint;
  const trimmed = url.replace(/\/+$/, "");
  const target = `${trimmed}/v1/ipc/${command}`;
  const timeoutMs = HEAVY_COMMANDS.has(command)
    ? HEAVY_TIMEOUT_MS
    : DEFAULT_TIMEOUT_MS;
  const controller = new AbortController();
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, timeoutMs);
  try {
    const resp = await fetch(target, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        "X-FVP-Auth": token,
      },
      body: JSON.stringify(toSnakeCase(args)),
      signal: controller.signal,
    });
    if (!resp.ok) {
      const txt = await resp.text();
      // Read-only device key refused this command. The Host is
      // reachable, so don't mark the connection as failing — just tell
      // the user (throttled, in case a bulk action fires many calls).
      if (resp.status === 403 && txt.includes("read-only key")) {
        const now = Date.now();
        if (now - lastReadOnlyToastAt > 3000) {
          lastReadOnlyToastAt = now;
          useAppStore.getState().showToast(READ_ONLY_KEY_MESSAGE, "info", 4000);
        }
        throw new Error(`Host ${command}: ${READ_ONLY_KEY_MESSAGE}`);
      }
      // An older Host that doesn't know a (newer, additive) command
      // answered, so it's reachable: don't flip the banner to "offline".
      if (resp.status === 404 && txt.includes("is not exposed by this Host")) {
        throw new Error(`Host ${command}: not supported by this Host`);
      }
      const msg = `Host ${command}: ${resp.status} ${txt}`;
      lastFailureAt = Date.now();
      lastFailureMessage = msg;
      notify();
      throw new Error(msg);
    }
    // Success: clear failure marker, stamp lastSuccessAt so the
    // lockout/banner can distinguish "never connected" from "blip".
    lastFailureAt = null;
    lastFailureMessage = null;
    lastSuccessAt = Date.now();
    notify();
    return (await resp.json()) as T;
  } catch (e) {
    if (timedOut) {
      // Treat a timeout like any network failure so the stale/lockout
      // banner logic kicks in.
      const msg = `Host didn't answer in ${Math.round(timeoutMs / 1000)} s (${command})`;
      lastFailureAt = Date.now();
      lastFailureMessage = msg;
      notify();
      throw new Error(msg);
    }
    if (!(e instanceof Error) || !e.message.startsWith("Host ")) {
      const msg = `Host unreachable (${command}): ${e}`;
      lastFailureAt = Date.now();
      lastFailureMessage = msg;
      notify();
      throw new Error(msg);
    }
    throw e;
  } finally {
    clearTimeout(timer);
  }
}

// ── Mode + dispatch ──────────────────────────────────────────────────

let currentMode: "standalone" | "host" | "client" | "sync" = "standalone";

export function setLibraryMode(m: "standalone" | "host" | "client" | "sync") {
  currentMode = m;
}
export function getLibraryMode(): "standalone" | "host" | "client" | "sync" {
  return currentMode;
}

/**
 * Library-aware invoke wrapper. In Client mode with a configured
 * endpoint, routes through the Host's HTTP API. Otherwise, falls
 * straight to Tauri's local invoke. The `command` arg is the BARE
 * command name (without the `library_` prefix); the local-invoke
 * branch adds the prefix back.
 *
 * Commands that MUST always run locally (per-install settings,
 * host-server lifecycle, PIN management, etc.) call `invoke` directly
 * — they're not routed through this wrapper.
 */
export async function libInvoke<T>(
  command: string,
  args?: Record<string, unknown>,
): Promise<T> {
  if (currentMode === "client" && cachedEndpoint) {
    return clientCall<T>(command, args);
  }
  return invoke<T>(`library_${command}`, args);
}

/** Read auto-discovery from the home folder (host-discovery.json +
 *  auth-token). Falls back to manually-configured host_address +
 *  host_auth_token in settings if the home folder lookup fails. */
export interface HomeDiscoverySnapshot {
  host_url: string;
  token: string;
  fvp_version: string | null;
  protocol: number | null;
  updated_at: number | null;
}
export async function readHomeDiscovery(): Promise<HomeDiscoverySnapshot | null> {
  return invoke<HomeDiscoverySnapshot | null>("library_read_home_discovery");
}
