// @ts-check
import { defineConfig } from "astro/config";
import { SITE_URL } from "./src/config.ts";

export default defineConfig({
  site: SITE_URL,
  // /how-it-works is served from how-it-works.html — exact, slash-free URLs
  // that the desktop app deep-links to.
  trailingSlash: "never",
  build: { format: "file" },
  devToolbar: { enabled: false },
  // Don't inherit the desktop app's PostCSS/Tailwind config from the repo root.
  vite: { css: { postcss: { plugins: [] } } },
});
