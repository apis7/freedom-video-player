import { invoke } from "@tauri-apps/api/core";
import type { Fingerprint, FreeFile, MatchResult } from "./types";

export const profileIpc = {
  computeFingerprint: (path: string) =>
    invoke<Fingerprint>("compute_fingerprint", { path }),
  scanFolderForProfiles: (videoPath: string) =>
    invoke<MatchResult[]>("scan_folder_for_profiles", { videoPath }),
  /** Fast first pass: `.free` files beside the video that are certainly
   *  its own (autosave name pairing, or recorded filename + size). No
   *  fingerprinting — runs the moment a video opens. */
  quickScanSidecarProfiles: (videoPath: string) =>
    invoke<MatchResult[]>("quick_scan_sidecar_profiles", { videoPath }),
  /** Agenda Notices in the `.free` files beside a video (oldest first,
   *  Creator autosave last). Cheap — no fingerprinting. */
  agendaNoticesForVideo: (videoPath: string) =>
    invoke<AgendaNoticeEntry[]>("agenda_notices_for_video", { videoPath }),
  loadProfile: (path: string) =>
    invoke<FreeFile>("load_profile", { path }),
  saveProfile: (path: string, profile: FreeFile) =>
    invoke<void>("save_profile", { path, profile }),
  verifyProfile: (profile: FreeFile) =>
    invoke<boolean>("verify_profile", { profile }),
  /** Atomic write; resolves to the autosave's new mtime (ms since epoch). */
  saveDraft: (videoPath: string, json: string) =>
    invoke<number | null>("save_draft", { videoPath, json }),
  loadDraft: (videoPath: string) =>
    invoke<string | null>("load_draft", { videoPath }),
  /** mtime (ms since epoch) of the video's autosave, null if absent. */
  draftMtime: (videoPath: string) =>
    invoke<number | null>("draft_mtime", { videoPath }),
  deleteDraft: (videoPath: string) =>
    invoke<void>("delete_draft", { videoPath }),
  fileExists: (path: string) => invoke<boolean>("file_exists", { path }),
  isDirectory: (path: string) => invoke<boolean>("is_directory", { path }),
};

export interface AgendaNoticeEntry {
  profile_path: string;
  profile_name: string;
  created: number;
  is_autosave: boolean;
  notice: import("./types").AgendaNotice;
}
