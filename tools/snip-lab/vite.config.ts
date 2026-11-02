import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

// Dependencies resolve from the FVP repo root's node_modules (Node walks up
// the directory tree), so the lab needs no npm install of its own.
export default defineConfig({
  plugins: [react()],
  clearScreen: false,
  server: { port: 5174, strictPort: true },
  build: { outDir: "dist", emptyOutDir: true },
});
