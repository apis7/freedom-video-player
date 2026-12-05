import { invoke } from "@tauri-apps/api/core";
import { FVP_SITE_URL } from "../siteConfig";
import type { Fingerprint, FreeFile, SourceDetails } from "./types";

/** Error shape every hub_* command rejects with (see src-tauri/src/hub). */
export interface HubError {
  /** `network`, `not_signed_in`, `unauthorized` (sign-in ended), `duplicate`,
   *  `rate_limited`, `wrong_credentials`, … or the Hub's own code. */
  code: string;
  message: string;
  status: number;
  profile_id?: number;
}

export function asHubError(e: unknown): HubError {
  if (e && typeof e === "object" && "message" in e && "code" in e) return e as HubError;
  return { code: "local", message: typeof e === "string" ? e : "Something went wrong. Please try again.", status: 0 };
}

export interface HubAccount {
  signed_in: boolean;
  username: string | null;
}

export interface HubMovieRef {
  id: number;
  title: string;
  year: number | null;
  imdb_id: string | null;
}

export interface HubCategory {
  name: string;
  count: number;
  ms: number;
}

/** A profile card from the Hub (see hub/README.md). */
export interface HubProfileCard {
  id: number;
  name: string;
  version: number;
  uploader: string;
  snip_count: number;
  total_cut_ms: number;
  total_affected_ms: number;
  duration_ms: number;
  categories: HubCategory[];
  maps_filtered: string | null;
  maps_unfiltered: string | null;
  has_agenda_notice: boolean;
  signed: boolean;
  downloads: number;
  created_at: string;
  /** When the author marked it finished (ISO date), if they did. */
  finished_at: string | null;
  /** The video file it was made from. */
  source: SourceDetails | null;
  movie: HubMovieRef;
}

export interface HubMatch extends HubProfileCard {
  quality: "exact" | "close";
}

/** `GET /api/profiles/:id`: the card, with MAPS as objects. */
export interface HubProfileDetail extends Omit<HubProfileCard, "maps_filtered" | "maps_unfiltered"> {
  maps_filtered: { tier: string; summary: string } | null;
  maps_unfiltered: { tier: string; summary: string } | null;
  latest_id: number;
}

export interface LibraryCandidate {
  path: string;
  title: string | null;
  year: number | null;
  matched_by: "imdb" | "title";
}

const site = FVP_SITE_URL;

export const hubIpc = {
  status: () => invoke<HubAccount>("hub_status"),
  check: () => invoke<HubAccount>("hub_check", { site }),
  signIn: (username: string, password: string) =>
    invoke<HubAccount>("hub_sign_in", { site, username, password }),
  signOut: () => invoke<void>("hub_sign_out", { site }),
  findMatches: (fingerprint: Fingerprint) =>
    invoke<HubMatch[]>("hub_find_matches", { site, fingerprint }),
  profile: (id: number) => invoke<HubProfileDetail>("hub_profile", { site, id }),
  download: (id: number, videoPath: string, profileName: string) =>
    invoke<string>("hub_download", { site, id, videoPath, profileName }),
  upload: (profile: FreeFile) =>
    invoke<{ id: number; movie_id: number; version: number }>("hub_upload", { site, profile }),
  takePendingDeepLink: () => invoke<string | null>("hub_take_pending_deep_link"),
  libraryCandidates: (imdbId: string | null, title: string, year: number | null) =>
    invoke<LibraryCandidate[]>("hub_library_candidates", { imdbId, title, year }),
};

/** `${FVP_SITE_URL}/hub/profile?id=…` path part. */
export function hubProfilePath(id: number): string {
  return `/hub/profile?id=${id}`;
}

/** The open file's details (same shape as a profile's `payload.source`). */
export async function currentSourceDetails(): Promise<{ path: string | null; source: SourceDetails } | null> {
  try {
    return await invoke<{ path: string | null; source: SourceDetails }>("get_source_details");
  } catch {
    return null;
  }
}

export const MAPS_TIER_LABEL: Record<string, string> = {
  family: "Family",
  teen: "Teen",
  adult: "Adult",
  married_adult: "Married Adult",
  degrading: "Degrading",
};
