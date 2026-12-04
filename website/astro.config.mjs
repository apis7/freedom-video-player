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
  vite: {
    css: { postcss: { plugins: [] } },
    // `npm run dev` only: send /api to a locally running hub (see hub/README.md).
    // The hub's SITE_ORIGIN must then be http://localhost:4321 and COOKIE_SECURE=false.
    server: { proxy: { "/api": "http://127.0.0.1:8080" } },
  },
});
