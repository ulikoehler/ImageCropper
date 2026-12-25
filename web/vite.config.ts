import { defineConfig } from "vite";

// Dev server proxies the Rust backend so the UI hot-reloads while
// `imagecropper album --serve=127.0.0.1:8790` (or crop) keeps running.
// Point the proxy at whatever addr/port the server bound.
const BACKEND = process.env.IC_BACKEND || "http://127.0.0.1:8790";
const WS_BACKEND = BACKEND.replace(/^http/, "ws");

export default defineConfig({
  server: {
    port: 5173,
    proxy: {
      "/data": { target: WS_BACKEND, ws: true },
      "/bulk": { target: WS_BACKEND, ws: true },
      "/orig": BACKEND,
      "/healthz": BACKEND,
      "/debugz": BACKEND,
    },
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
    assetsDir: "assets",
  },
});
