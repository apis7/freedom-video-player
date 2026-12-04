// Site-wide settings. Every page reads from here, so moving the site to a new
// domain (or changing the contact address) is a one-line change.

/** Public origin of this site, no trailing slash. Used for canonical URLs, OG tags and the sitemap. */
export const SITE_URL = "https://freedomvideoplayer.online";

/** Where /download/latest sends people (nginx 302 + static fallback page). */
export const RELEASES_URL = "https://github.com/apis7/freedom-video-player/releases/latest";

/** Source code repository. */
export const REPO_URL = "https://github.com/apis7/freedom-video-player";

/** Public contact address. Set to "" to hide it everywhere; pages then show a neutral line instead. */
export const CONTACT_EMAIL = "hello@freedomvideoplayer.online";

// ---- derived values (no need to edit) ----
export const ALL_RELEASES_URL = `${REPO_URL}/releases`;
export const SITE_NAME = "Freedom Video Player";
export const TAGLINE = "Freedom Video Player. Helping you hit the ‘skip’ button.";
/** "Last updated" on /privacy and /terms. */
export const LEGAL_UPDATED = "3 December 2026";
/** "Last updated" on /dmca (unchanged since the first version). */
export const DMCA_UPDATED = "2 December 2026";
export const FILM_CREDIT = "Sprite Fright © Blender Foundation | studio.blender.org — CC BY 4.0";
