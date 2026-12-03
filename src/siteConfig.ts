/**
 * The FVP website. ONE place for its address: moving the site to another
 * domain is a one-line change here (plus a redirect on the old domain).
 */
export const FVP_SITE_HOST = "freedomvideoplayer.online";
export const FVP_SITE_URL = `https://${FVP_SITE_HOST}`;

/** Open a page of the FVP website in the default browser. The site is
 *  trusted, so there's no "open external link?" prompt. */
export async function openFvpSite(path = "/"): Promise<void> {
  const { openExternalUrl } = await import("./utils/openExternalUrl");
  await openExternalUrl(FVP_SITE_URL + path, { trustedHostSuffixes: [FVP_SITE_HOST] });
}
