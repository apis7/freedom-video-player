import type { APIRoute } from "astro";
import { SITE_URL } from "../config";

// Account and form pages have nothing to index (they also carry <meta name="robots" content="noindex">).
const DISALLOW = ["/account", "/login", "/signup", "/hub/upload"];

export const GET: APIRoute = () =>
  new Response(
    `User-agent: *\nAllow: /\n${DISALLOW.map((p) => `Disallow: ${p}\n`).join("")}\nSitemap: ${SITE_URL}/sitemap.xml\n`,
    { headers: { "Content-Type": "text/plain; charset=utf-8" } },
  );
