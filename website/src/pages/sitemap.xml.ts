import type { APIRoute } from "astro";
import { SITE_URL } from "../config";

const paths = ["/", "/how-it-works", "/download", "/hub", "/hub/help", "/terms", "/privacy", "/dmca"];

export const GET: APIRoute = () => {
  const urls = paths
    .map((p) => `  <url><loc>${SITE_URL}${p === "/" ? "/" : p}</loc></url>`)
    .join("\n");
  const xml = `<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n${urls}\n</urlset>\n`;
  return new Response(xml, { headers: { "Content-Type": "application/xml; charset=utf-8" } });
};
