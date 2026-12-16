import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

declare const process: { env: Record<string, string | undefined> };

// In dev, /api, /ws and /mcp go to a local `dispatchd serve` on :8080.
// GitHub Pages serves the built console from /project-dispatch/.
const api = process.env.DISPATCH_DEV_API ?? "http://127.0.0.1:8080";

export default defineConfig({
  base: process.env.PAGES_BASE ?? "/",
  plugins: [react()],
  server: {
    proxy: {
      "/api": api,
      "/mcp": api,
      "/ws": { target: api, ws: true },
    },
  },
  build: {
    target: "es2022",
    sourcemap: true,
    // The projected-ready basemap (US states, coastlines) is ~450 KB of JSON.
    chunkSizeWarningLimit: 900,
  },
});
