import { create } from "zustand";
import { hubIpc, type HubAccount } from "../ipc/hub";

/**
 * FVP Hub UI state: who's signed in, and which Hub dialog is open.
 * Kept apart from the big app store; nothing here is persisted (the
 * sign-in itself lives in Windows Credential Manager, read via hub_status).
 */
interface HubState {
  /** null until first loaded. */
  account: HubAccount | null;
  refreshAccount: () => Promise<void>;
  setAccount: (a: HubAccount) => void;

  /** "Find profiles on the FVP Hub" for the open video. */
  findOpen: boolean;
  /** "Upload to FVP Hub" from the Creator. */
  uploadOpen: boolean;
  /** "Open in FVP" link being handled (profile id). */
  deepLinkId: number | null;
  openFind: () => void;
  openUpload: () => void;
  openDeepLink: (id: number) => void;
  closeAll: () => void;
}

export const useHubStore = create<HubState>((set) => ({
  account: null,
  refreshAccount: async () => {
    try {
      set({ account: await hubIpc.status() });
    } catch {
      set({ account: { signed_in: false, username: null } });
    }
  },
  setAccount: (account) => set({ account }),

  findOpen: false,
  uploadOpen: false,
  deepLinkId: null,
  openFind: () => set({ findOpen: true, uploadOpen: false, deepLinkId: null }),
  openUpload: () => set({ uploadOpen: true, findOpen: false, deepLinkId: null }),
  openDeepLink: (id) => set({ deepLinkId: id, findOpen: false, uploadOpen: false }),
  closeAll: () => set({ findOpen: false, uploadOpen: false, deepLinkId: null }),
}));

/** `fvp://profile/<id>` (optional trailing slash / query) → id. */
export function parseDeepLink(url: string): number | null {
  const m = /^fvp:\/\/profile\/(\d{1,15})\/?(?:[?#].*)?$/i.exec(url.trim());
  if (!m) return null;
  const id = Number(m[1]);
  return Number.isSafeInteger(id) && id > 0 ? id : null;
}

const HINT_KEY = "fvp.hubHintDone";
/** The one-time "Find profiles on the FVP Hub" hint by the profile chip. */
export function hubHintDone(): boolean {
  try {
    return localStorage.getItem(HINT_KEY) === "1";
  } catch {
    return true;
  }
}
export function markHubHintDone(): void {
  try {
    localStorage.setItem(HINT_KEY, "1");
  } catch {
    /* ignore */
  }
}
